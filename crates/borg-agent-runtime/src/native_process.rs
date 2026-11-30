use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use borg_provider::provider::ModelInputAttachment;
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{Notify, broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::command_changes::{CommandChange, CommandChangeBaseline};
use crate::{RuntimeProcessStatus, RuntimeProcessStream, SessionEvent, SessionEventKind};

const MAX_ACTIVE_PROCESSES: usize = 8;
const CAPTURE_BYTES: usize = 512 * 1024;
const DEFAULT_YIELD_MS: u64 = 10_000;
const MAX_YIELD_MS: u64 = 30_000;
const DEFAULT_OUTPUT_TOKENS: usize = 10_000;
const MAX_OUTPUT_TOKENS: usize = 64_000;
const JOURNAL_OUTPUT_TOKENS: usize = 16_384;

/// Private directory where a child process hands images back out of band.
///
/// Images cannot travel in stdout: `exec` captures it into [`HeadTailBuffer`]
/// and renders it down to a token budget, so a screenshot's base64 is cut by
/// `… bytes omitted …` before anything can parse it. Raising those limits
/// would push megabytes of base64 through the scrubber, journal, and
/// tool-result bound on every read. Instead each image is written here and
/// drained into the snapshot, leaving a short descriptor in stdout. Riding an
/// inherited variable rather than stdout, it survives pipes, redirection, and
/// subshells.
pub(crate) const ATTACHMENT_SPOOL_ENV: &str = "BORG_ATTACHMENT_SPOOL";
/// Safety bound only; the per-result image policy lives in
/// `native_harness::split_tool_result_attachments`.
const MAX_SPOOLED_ATTACHMENTS_PER_DRAIN: usize = 20;
/// Generous next to the harness' 6 MiB base64 limit, so a slightly oversized
/// envelope is reported by the harness rather than vanishing here.
const MAX_SPOOLED_ATTACHMENT_BYTES: u64 = 12 * 1024 * 1024;
/// Per-drain ceiling across all images together, so many merely-legal files
/// cannot add up to an unbounded read.
const MAX_SPOOL_DRAIN_TOTAL_BYTES: u64 = 24 * 1024 * 1024;
/// What a raw image file is fitted under, so its base64 lands within the
/// harness' 6 MiB limit.
const MAX_SPOOLED_IMAGE_BYTES: u64 = 6 * 1024 * 1024 / 4 * 3;
/// The largest raw image file read for fitting.
const MAX_SPOOLED_IMAGE_SOURCE_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct ProcessManager {
    inner: Arc<ProcessManagerInner>,
}

#[derive(Debug)]
struct ProcessManagerInner {
    /// Interpreter every command of this session runs under. Resolved once,
    /// when the session's process manager is built, so a session keeps the
    /// shell it started with and a later choice applies to new sessions.
    shell: Shell,
    /// Identity every command of this session commits under, when the operator
    /// configured one. `None` is the default and exports nothing.
    identity: Option<GitIdentity>,
    processes: Mutex<HashMap<Uuid, Arc<ProcessEntry>>>,
    recovered_sessions: Mutex<HashSet<Uuid>>,
    updates: broadcast::Sender<(Uuid, Option<Vec<u8>>)>,
}

struct ProcessStartupGuard {
    manager: Arc<ProcessManagerInner>,
    process_id: Uuid,
    pid: Option<u32>,
}

impl Drop for ProcessStartupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            force_kill_process_tree_now(pid);
            self.manager
                .processes
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&self.process_id);
        }
    }
}

#[derive(Debug)]
struct ProcessEntry {
    process_id: Uuid,
    session_id: Uuid,
    origin_tool_call_id: Option<String>,
    command_context: crate::execution::ExecutionCommandContext,
    command: String,
    cwd: PathBuf,
    pid: u32,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    output: Mutex<ProcessOutput>,
    status: Mutex<ProcessStatus>,
    changed: Notify,
    finished: Notify,
    cancellation: CancellationToken,
    updates: broadcast::Sender<(Uuid, Option<Vec<u8>>)>,
    /// Private directory this process may drop images into. `None` when the
    /// directory could not be created, in which case the process simply has no
    /// image channel and everything else behaves exactly as before.
    attachment_spool: Option<PathBuf>,
    /// Why this process has no image channel, when it has none.
    attachment_channel_error: Option<String>,
    changes: Mutex<Vec<CommandChange>>,
}

impl Drop for ProcessEntry {
    fn drop(&mut self) {
        // The registry drops its handle as soon as the process is reaped, so
        // this is the one place that covers every exit path: normal exit,
        // timeout, cancellation, `terminate_session`, and the startup guard.
        if let Some(spool) = &self.attachment_spool {
            let _ = std::fs::remove_dir_all(spool);
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ProcessOutput {
    stdout: HeadTailBuffer,
    stderr: HeadTailBuffer,
    journaled_stdout_bytes: usize,
    journaled_stderr_bytes: usize,
}

#[derive(Debug, Clone, Default)]
struct ProcessStatus {
    running: bool,
    exit_code: Option<i32>,
    timed_out: bool,
    terminated: bool,
    error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct HeadTailBuffer {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: usize,
}

#[derive(Debug, Serialize)]
pub struct ProcessSnapshot {
    pub session_id: Uuid,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub command: String,
    pub cwd: PathBuf,
    pub stdout: String,
    pub stderr: String,
    pub stdout_omitted_bytes: usize,
    pub stderr_omitted_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Images this process handed back out of band, serialized under the same
    /// top-level key the native harness already lifts out of a tool result.
    /// That is the whole point of the key name: once the snapshot carries it at
    /// the top level, `split_tool_result_attachments` turns these into real
    /// typed provider vision attachments with no provider-specific code, so
    /// every model backend gets pixels instead of base64 text.
    #[serde(rename = "borg_attachments", skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<ModelInputAttachment>,
    /// Images the process offered that could not be delivered, and why. Named
    /// apart from the harness' own `dropped_attachments` so the two sets of
    /// reasons cannot overwrite each other, and reported to the model so a
    /// missing screenshot is explained rather than silently absent.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachment_errors: Vec<String>,
    /// Text changes observed between this process starting and completing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<CommandChange>,
}

impl Default for ProcessManager {
    fn default() -> Self {
        Self {
            inner: Arc::new(ProcessManagerInner {
                shell: Shell::resolve(),
                identity: GitIdentity::resolve(),
                processes: Mutex::new(HashMap::new()),
                recovered_sessions: Mutex::new(HashSet::new()),
                updates: broadcast::channel(256).0,
            }),
        }
    }
}

impl ProcessManager {
    pub(crate) fn subscribe_output(&self) -> broadcast::Receiver<(Uuid, Option<Vec<u8>>)> {
        self.inner.updates.subscribe()
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn exec(
        &self,
        owner_session_id: Uuid,
        root: &Path,
        command: String,
        workdir: Option<&str>,
        yield_time_ms: Option<u64>,
        max_output_tokens: Option<usize>,
        timeout_ms: u64,
        journal: Option<std::sync::Arc<dyn crate::SessionStore>>,
    ) -> Result<ProcessSnapshot> {
        self.exec_with_environment(
            owner_session_id,
            root,
            command,
            workdir,
            yield_time_ms,
            max_output_tokens,
            timeout_ms,
            journal,
            &BTreeMap::new(),
        )
        .await
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn exec_with_environment(
        &self,
        owner_session_id: Uuid,
        root: &Path,
        command: String,
        workdir: Option<&str>,
        yield_time_ms: Option<u64>,
        max_output_tokens: Option<usize>,
        timeout_ms: u64,
        journal: Option<std::sync::Arc<dyn crate::SessionStore>>,
        environment: &BTreeMap<String, String>,
    ) -> Result<ProcessSnapshot> {
        self.exec_with_cancel_and_environment(
            owner_session_id,
            root,
            command,
            workdir,
            yield_time_ms,
            max_output_tokens,
            timeout_ms,
            journal,
            CancellationToken::new(),
            environment,
            true,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn exec_with_cancel(
        &self,
        owner_session_id: Uuid,
        root: &Path,
        command: String,
        workdir: Option<&str>,
        yield_time_ms: Option<u64>,
        max_output_tokens: Option<usize>,
        timeout_ms: u64,
        journal: Option<std::sync::Arc<dyn crate::SessionStore>>,
        cancel: CancellationToken,
    ) -> Result<ProcessSnapshot> {
        self.exec_with_cancel_and_environment(
            owner_session_id,
            root,
            command,
            workdir,
            yield_time_ms,
            max_output_tokens,
            timeout_ms,
            journal,
            cancel,
            &BTreeMap::new(),
            true,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn exec_with_cancel_and_environment(
        &self,
        owner_session_id: Uuid,
        root: &Path,
        command: String,
        workdir: Option<&str>,
        yield_time_ms: Option<u64>,
        max_output_tokens: Option<usize>,
        timeout_ms: u64,
        journal: Option<std::sync::Arc<dyn crate::SessionStore>>,
        cancel: CancellationToken,
        environment: &BTreeMap<String, String>,
        capture_changes: bool,
        process_id: Option<Uuid>,
    ) -> Result<ProcessSnapshot> {
        let cancel = cancel.child_token();
        ensure!(!cancel.is_cancelled(), "process execution was cancelled");
        let cwd = resolve_workdir(root, workdir)?;
        let active = self
            .inner
            .processes
            .lock()
            .expect("native process registry lock poisoned")
            .values()
            .filter(|entry| {
                entry.session_id == owner_session_id
                    && entry
                        .status
                        .lock()
                        .expect("native process status lock poisoned")
                        .running
            })
            .count();
        if active >= MAX_ACTIVE_PROCESSES {
            bail!(
                "this agent session already has {MAX_ACTIVE_PROCESSES} active processes; finish or terminate one before starting another"
            );
        }

        let baseline_cwd = cwd.clone();
        let baseline_command = command.clone();
        let change_baseline = if capture_changes {
            tokio::task::spawn_blocking(move || {
                CommandChangeBaseline::capture_command(&baseline_cwd, &baseline_command)
            })
            .await
            .ok()
            .flatten()
        } else {
            None
        };

        let process_id = process_id.unwrap_or_else(Uuid::new_v4);
        let (attachment_spool, attachment_channel_error) = match create_attachment_spool(process_id)
        {
            Ok(spool) => (Some(spool), None),
            Err(error) => (None, Some(error)),
        };
        let mut process = self.inner.shell.command(&command);
        crate::process_environment::configure_host_child_environment(&mut process);
        process.envs(environment);
        // Applied last, after the caller's environment and after the sanitized
        // hosted profile: the operator's identity is a decision about who
        // authored a commit, so neither a session-scoped variable nor an
        // emptied environment may drop it. Unset changes nothing.
        if let Some(identity) = &self.inner.identity {
            identity.apply(&mut process);
        }
        // Set after the caller's environment so a session-scoped variable can
        // never shadow this process' own private spool with another one's.
        if let Some(spool) = &attachment_spool {
            process.env(ATTACHMENT_SPOOL_ENV, spool);
        } else {
            // A stale value inherited from the supervisor would point a child
            // at a directory nobody drains.
            process.env_remove(ATTACHMENT_SPOOL_ENV);
        }
        process
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        process.process_group(0);
        #[cfg(windows)]
        process.creation_flags(0x0000_0200);

        let mut child = process
            .spawn()
            .with_context(|| format!("failed to start shell command `{command}`"))?;
        let pid = child
            .id()
            .context("spawned command did not expose a process id")?;
        let mut startup = ProcessStartupGuard {
            manager: self.inner.clone(),
            process_id,
            pid: Some(pid),
        };
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().context("command stdout pipe missing")?;
        let stderr = child.stderr.take().context("command stderr pipe missing")?;
        let entry = Arc::new(ProcessEntry {
            process_id,
            session_id: owner_session_id,
            origin_tool_call_id: environment.get("BORG_TOOL_CALL_ID").cloned(),
            // This is the host-issued request environment, not the child's
            // mutable SDK environment or its socket payload.
            command_context: crate::execution::ExecutionCommandContext::capture(
                cancel.clone(),
                environment
                    .get("BORG_AGENT_TOOL_APPROVED")
                    .map(String::as_str)
                    == Some("1"),
            ),
            command,
            cwd,
            pid,
            stdin: tokio::sync::Mutex::new(stdin),
            output: Mutex::new(ProcessOutput::default()),
            status: Mutex::new(ProcessStatus {
                running: true,
                ..ProcessStatus::default()
            }),
            changed: Notify::new(),
            finished: Notify::new(),
            cancellation: cancel.clone(),
            updates: self.inner.updates.clone(),
            attachment_spool,
            attachment_channel_error,
            changes: Mutex::new(Vec::new()),
        });
        self.inner
            .processes
            .lock()
            .expect("native process registry lock poisoned")
            .insert(process_id, Arc::clone(&entry));

        if let Some(store) = journal.as_ref()
            && let Err(error) = append_runtime_event(
                store.as_ref(),
                owner_session_id,
                SessionEventKind::RuntimeProcessStarted {
                    process_id,
                    pid,
                    command: entry.command.clone(),
                    cwd: entry.cwd.clone(),
                    tool_call_id: crate::watch::action_tool_call_id(),
                },
            )
            .await
        {
            self.inner
                .processes
                .lock()
                .expect("native process registry lock poisoned")
                .remove(&process_id);
            entry.stdin.lock().await.take();
            terminate_process_tree(pid).await;
            let _ = child.wait().await;
            startup.pid = None;
            // Tool boundaries often display only Error::to_string(). Keep the journal cause visible there;
            // otherwise a transient database failure is indistinguishable from a process-spawn failure.
            let message = format!("failed to journal native process start: {error:#}");
            return Err(error.context(message));
        }

        // Pipe draining must not wait on database publication: otherwise a
        // journal backlog is mistaken for an escaped descendant holding a pipe.
        // The stream byte caps below also bound this publication queue.
        let (output_sender, output_receiver) = mpsc::unbounded_channel();
        let output_journal_task = journal.clone().map(|store| {
            tokio::spawn(journal_process_output(
                output_receiver,
                Arc::clone(&entry),
                store,
            ))
        });
        let sender = journal.as_ref().map(|_| output_sender);
        let stdout_task = tokio::spawn(read_pipe(
            stdout,
            Arc::clone(&entry),
            OutputStream::Stdout,
            sender.clone(),
        ));
        let stderr_task = tokio::spawn(read_pipe(
            stderr,
            Arc::clone(&entry),
            OutputStream::Stderr,
            sender.clone(),
        ));
        drop(sender);
        tokio::spawn(supervise_process(
            child,
            Arc::clone(&entry),
            Duration::from_millis(timeout_ms),
            (stdout_task, stderr_task),
            output_journal_task,
            journal,
            change_baseline,
        ));
        startup.pid = None;

        let yield_for =
            Duration::from_millis(yield_time_ms.unwrap_or(DEFAULT_YIELD_MS).min(MAX_YIELD_MS));
        // Subscribe before the check so an exit in between still wakes us.
        let finished = entry.finished.notified();
        if entry
            .status
            .lock()
            .expect("native process status lock poisoned")
            .running
        {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        wait_for_process_finish(&entry),
                    )
                    .await;
                    let status = entry
                        .status
                        .lock()
                        .expect("native process status lock poisoned")
                        .clone();
                    if let Some(error) = status.error {
                        bail!("process execution was cancelled; cleanup failed: {error}");
                    }
                    if !status.running {
                        self.inner
                            .processes
                            .lock()
                            .expect("native process registry lock poisoned")
                            .remove(&process_id);
                    }
                    bail!("process execution was cancelled");
                }
                _ = tokio::time::timeout(yield_for, finished) => {}
            }
        }
        let result = snapshot(
            process_id,
            &entry,
            max_output_tokens.unwrap_or(DEFAULT_OUTPUT_TOKENS),
        );
        if !result.running {
            self.inner
                .processes
                .lock()
                .expect("native process registry lock poisoned")
                .remove(&process_id);
        }
        Ok(result)
    }

    pub(crate) async fn write_stdin(
        &self,
        owner_session_id: Uuid,
        process_id: Uuid,
        chars: Option<&str>,
        terminate: bool,
        yield_time_ms: Option<u64>,
        max_output_tokens: Option<usize>,
    ) -> Result<ProcessSnapshot> {
        let entry = self.entry(owner_session_id, process_id)?;
        if terminate {
            entry.cancellation.cancel();
            let _ =
                tokio::time::timeout(Duration::from_secs(2), wait_for_process_finish(&entry)).await;
        } else if let Some(chars) = chars.filter(|chars| !chars.is_empty()) {
            let mut stdin = entry.stdin.lock().await;
            let pipe = stdin
                .as_mut()
                .context("process stdin is closed or the process has exited")?;
            pipe.write_all(chars.as_bytes()).await?;
            pipe.flush().await?;
        }
        let yield_for = Duration::from_millis(yield_time_ms.unwrap_or(250).min(MAX_YIELD_MS));
        let changed = entry.changed.notified();
        if yield_for != Duration::ZERO
            && entry
                .status
                .lock()
                .expect("native process status lock poisoned")
                .running
        {
            let _ = tokio::time::timeout(yield_for, changed).await;
        }
        let result = snapshot(
            process_id,
            &entry,
            max_output_tokens.unwrap_or(DEFAULT_OUTPUT_TOKENS),
        );
        if !result.running {
            self.inner
                .processes
                .lock()
                .expect("native process registry lock poisoned")
                .remove(&process_id);
        }
        Ok(result)
    }

    /// Stop an owned command and await terminal publication, not a short exec
    /// polling snapshot. A retired entry has already completed. Keep session
    /// ownership checks when the entry is present (never stop a foreign process).
    pub(crate) async fn terminate_and_wait(&self, owner: Uuid, process_id: Uuid) -> Result<()> {
        let entry = self
            .inner
            .processes
            .lock()
            .expect("native process registry lock poisoned")
            .get(&process_id)
            .cloned();
        let Some(entry) = entry else {
            return Ok(());
        };
        ensure!(
            entry.session_id == owner,
            "process belongs to another agent session"
        );
        entry.cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(30), wait_for_process_finish(&entry))
            .await
            .context("command cancellation did not reach terminal state within 30 seconds")?;
        Ok(())
    }

    pub(crate) fn command_context(
        &self,
        owner_session_id: Uuid,
        parent: &str,
    ) -> Option<crate::execution::ExecutionCommandContext> {
        self.inner
            .processes
            .lock()
            .expect("native process registry lock poisoned")
            .values()
            .find(|entry| {
                entry.session_id == owner_session_id
                    && entry.origin_tool_call_id.as_deref() == Some(parent)
                    && entry
                        .status
                        .lock()
                        .expect("native process status lock poisoned")
                        .running
                    && !entry.command_context.cancellation.is_cancelled()
            })
            .map(|entry| entry.command_context.clone())
    }

    fn entry(&self, owner_session_id: Uuid, process_id: Uuid) -> Result<Arc<ProcessEntry>> {
        let entry = self
            .inner
            .processes
            .lock()
            .expect("native process registry lock poisoned")
            .get(&process_id)
            .cloned()
            .with_context(|| format!("unknown or expired process session `{process_id}`"))?;
        if entry.session_id != owner_session_id {
            bail!("process session `{process_id}` belongs to another agent session");
        }
        Ok(entry)
    }

    pub(crate) async fn terminate_session(&self, owner_session_id: Uuid) -> Result<()> {
        let entries = {
            let processes = self
                .inner
                .processes
                .lock()
                .expect("native process registry lock poisoned");
            processes
                .values()
                .filter(|entry| entry.session_id == owner_session_id)
                .cloned()
                .collect::<Vec<_>>()
        };
        for entry in &entries {
            entry.cancellation.cancel();
        }
        let drained = tokio::time::timeout(
            Duration::from_secs(5),
            futures::future::join_all(entries.iter().map(wait_for_process_finish)),
        )
        .await;
        let mut errors = Vec::new();
        for entry in entries {
            let status = entry
                .status
                .lock()
                .expect("native process status lock poisoned");
            if status.running {
                continue;
            }
            if let Some(error) = &status.error {
                errors.push(format!("{}: {error}", entry.process_id));
            }
            drop(status);
            self.inner
                .processes
                .lock()
                .expect("native process registry lock poisoned")
                .remove(&entry.process_id);
        }
        ensure!(
            drained.is_ok(),
            "timed out waiting for session process cleanup"
        );
        ensure!(
            errors.is_empty(),
            "session process cleanup failed: {}",
            errors.join("; ")
        );
        Ok(())
    }

    pub(crate) async fn recover_session(
        &self,
        session_id: Uuid,
        store: std::sync::Arc<dyn crate::SessionStore>,
    ) -> Result<()> {
        {
            let mut recovered = self
                .inner
                .recovered_sessions
                .lock()
                .expect("native process recovery lock poisoned");
            if !recovered.insert(session_id) {
                return Ok(());
            }
        }

        let result = self.recover_session_inner(session_id, store).await;
        if result.is_err() {
            self.inner
                .recovered_sessions
                .lock()
                .expect("native process recovery lock poisoned")
                .remove(&session_id);
        }
        result
    }

    async fn recover_session_inner(
        &self,
        session_id: Uuid,
        store: std::sync::Arc<dyn crate::SessionStore>,
    ) -> Result<()> {
        if store.state(session_id).await?.active_processes.is_empty() {
            return Ok(());
        }
        let processes = replay_process_events(&store.read(session_id).await?);
        for process in processes.into_values().filter(|process| !process.completed) {
            if self.has_process(session_id, process.process_id) {
                continue;
            }
            if process_is_alive(process.pid) {
                terminate_process_tree(process.pid).await;
            }
            let (stdout, stdout_omitted_bytes) =
                process.output.stdout.render(JOURNAL_OUTPUT_TOKENS);
            let (stderr, stderr_omitted_bytes) =
                process.output.stderr.render(JOURNAL_OUTPUT_TOKENS);
            append_runtime_completed(
                store.as_ref(),
                session_id,
                process.process_id,
                process.pid,
                RuntimeProcessStatus::Orphaned,
                None,
                false,
                stdout,
                stderr,
                stdout_omitted_bytes,
                stderr_omitted_bytes,
                Some(
                    "native process owner was lost; the process was recovered and terminated"
                        .to_string(),
                ),
                Vec::new(),
            )
            .await?;
        }
        Ok(())
    }

    fn has_process(&self, session_id: Uuid, process_id: Uuid) -> bool {
        self.inner
            .processes
            .lock()
            .expect("native process registry lock poisoned")
            .get(&process_id)
            .is_some_and(|entry| entry.session_id == session_id)
    }
}

impl Drop for ProcessManagerInner {
    fn drop(&mut self) {
        let entries = self
            .processes
            .get_mut()
            .expect("native process registry lock poisoned");
        for entry in entries.values() {
            if entry
                .status
                .lock()
                .expect("native process status lock poisoned")
                .running
            {
                terminate_process_tree_now(entry.pid);
            }
        }
    }
}

impl HeadTailBuffer {
    fn from_text(text: &str) -> Self {
        let mut buffer = Self::default();
        buffer.push(text.as_bytes());
        buffer
    }

    fn push(&mut self, bytes: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        let half = CAPTURE_BYTES / 2;
        let head_remaining = half.saturating_sub(self.head.len());
        let head_bytes = head_remaining.min(bytes.len());
        self.head.extend_from_slice(&bytes[..head_bytes]);
        for byte in &bytes[head_bytes..] {
            if self.tail.len() == half {
                self.tail.pop_front();
            }
            self.tail.push_back(*byte);
        }
    }

    fn render(&self, max_tokens: usize) -> (String, usize) {
        let max_bytes = max_tokens.clamp(1, MAX_OUTPUT_TOKENS).saturating_mul(4);
        let available = self.head.len().saturating_add(self.tail.len());
        let (head_keep, tail_keep) = if available <= max_bytes {
            (self.head.len(), self.tail.len())
        } else {
            let head_keep = max_bytes.div_ceil(2).min(self.head.len());
            (
                head_keep,
                max_bytes.saturating_sub(head_keep).min(self.tail.len()),
            )
        };
        let omitted = self.total_bytes.saturating_sub(head_keep + tail_keep);
        let mut bytes = Vec::with_capacity(head_keep + tail_keep + 80);
        bytes.extend_from_slice(&self.head[..head_keep]);
        if omitted > 0 {
            bytes.extend_from_slice(format!("\n… {omitted} bytes omitted …\n").as_bytes());
        }
        if tail_keep > 0 {
            bytes.extend(self.tail.iter().skip(self.tail.len() - tail_keep));
        }
        // Redact high-confidence secrets before the output reaches the model or
        // the durable completion event. `render` assembles the full bounded
        // string, so a credential is never split across a read boundary here.
        let rendered =
            crate::secret_scrub::scrub_secrets(&String::from_utf8_lossy(&bytes)).into_owned();
        (rendered, omitted)
    }
}

/// Create this process' private image spool. Failure is not fatal: the process
/// runs with no image channel, exactly as it did before this channel existed.
/// Losing the image channel is reported, not swallowed: without it a
/// screenshot silently degrades back into truncated base64 text, which is the
/// exact failure this channel exists to prevent.
fn create_attachment_spool(process_id: Uuid) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!("borg-attachments-{}", process_id.simple()));
    let mut builder = std::fs::DirBuilder::new();
    // A screenshot can show anything on the user's desktop, and the system
    // temporary directory is shared. Owner-only, and non-recursive so this
    // never adopts a directory — or a symlink — somebody else put here.
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(&dir) {
        Ok(()) => Ok(dir),
        Err(error) => {
            tracing::warn!(
                %process_id,
                %error,
                "failed to create the process image spool; this command cannot return images"
            );
            Err(format!(
                "image channel unavailable: {} ({error})",
                dir.display()
            ))
        }
    }
}

/// Take every image the process has handed over since the last snapshot.
///
/// Publishing is a rename, so a file with a final suffix is always complete.
/// Draining removes it, so each image is delivered once; this is delivery
/// semantics only, since conversation replay still carries the image.
///
/// The child chooses this content, so reads are bounded per file and in total,
/// and only regular files are opened. Refusals are reported rather than
/// dropped: a missing screenshot the model cannot explain is worse than an
/// error it can.
fn drain_attachment_spool(dir: &Path) -> (Vec<ModelInputAttachment>, Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (Vec::new(), Vec::new());
    };
    // Writers prefix a timestamp, so sorting by name replays images in the
    // order produced. `.tmp` is a publish in progress; `.json` is an envelope;
    // anything else is an image file dropped in as-is.
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_none_or(|suffix| suffix != "tmp"))
        .collect();
    files.sort();

    let mut attachments = Vec::new();
    let mut errors = Vec::new();
    let mut total = 0u64;
    for path in files {
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        let outcome = read_spooled_attachment(&path, attachments.len(), total);
        // Removed whether or not it could be delivered: a file that failed
        // once must not be retried against a later, unrelated tool result.
        let _ = std::fs::remove_file(&path);
        match outcome {
            Ok(attachment) => {
                total = total.saturating_add(attachment.data_base64.len() as u64);
                attachments.push(attachment);
            }
            Err(error) => errors.push(format!("{name}: {error}")),
        }
    }
    (attachments, errors)
}

fn read_spooled_attachment(
    path: &Path,
    delivered: usize,
    total: u64,
) -> Result<ModelInputAttachment> {
    ensure!(
        delivered < MAX_SPOOLED_ATTACHMENTS_PER_DRAIN,
        "more than {MAX_SPOOLED_ATTACHMENTS_PER_DRAIN} images in one result"
    );
    // `symlink_metadata` does not follow the link, so this rejects the link
    // itself instead of quietly measuring whatever it points at.
    let metadata = std::fs::symlink_metadata(path).context("unreadable")?;
    ensure!(metadata.is_file(), "not a regular file");
    // A `.json` file is an envelope carrying base64; anything else is the
    // image itself, and gets the tighter raw-bytes ceiling.
    let envelope = path.extension().is_some_and(|suffix| suffix == "json");
    let ceiling = if envelope {
        MAX_SPOOLED_ATTACHMENT_BYTES
    } else {
        MAX_SPOOLED_IMAGE_SOURCE_BYTES
    };
    ensure!(metadata.len() <= ceiling, "image exceeds {ceiling} bytes");
    let remaining = MAX_SPOOL_DRAIN_TOTAL_BYTES.saturating_sub(total);
    ensure!(
        remaining > 0,
        "images exceed the total size allowed per result"
    );

    // Bounded even if the file grew, or was swapped, between the check above
    // and this open: `take` is what actually limits the read. A raw image is
    // fitted after reading, so only an envelope counts against the total here.
    let limit = if envelope {
        metadata.len().min(remaining)
    } else {
        metadata.len()
    };
    let mut bytes = Vec::with_capacity(limit as usize);
    // Fully qualified: `read_to_end` would otherwise resolve to tokio's async
    // extension trait, which is in scope here.
    let mut reader =
        std::io::Read::take(std::fs::File::open(path).context("unreadable")?, limit + 1);
    std::io::Read::read_to_end(&mut reader, &mut bytes).context("unreadable")?;
    ensure!(
        bytes.len() as u64 <= limit,
        "image grew past its allowed size"
    );
    if envelope {
        return serde_json::from_slice::<ModelInputAttachment>(&bytes)
            .context("not a valid image attachment");
    }
    // The name is decoration. What the file actually contains decides the
    // media type, so a `.png` that is really a JPEG is sent correctly instead
    // of failing to decode at the provider.
    let mut media_type = image_media_type(&bytes).context("not a PNG, JPEG, GIF, or WebP image")?;
    image::load_from_memory(&bytes).context("image cannot be decoded")?;
    let budget = MAX_SPOOLED_IMAGE_BYTES.min(remaining / 4 * 3) as usize;
    if bytes.len() > budget {
        bytes = crate::subagents::fit_image(&bytes, budget)?;
        media_type = image_media_type(&bytes).context("a fitted image must be PNG or JPEG")?;
    }
    Ok(ModelInputAttachment {
        media_type: media_type.to_string(),
        data_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
        filename: path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned()),
    })
}

/// Identify an image by signature. Only formats a vision model can be shown
/// are accepted; anything else is refused here rather than failing later.
pub(crate) fn image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn snapshot(process_id: Uuid, entry: &ProcessEntry, max_output_tokens: usize) -> ProcessSnapshot {
    // Drained before the output lock is taken: this touches the filesystem and
    // has nothing to do with the stdout buffers.
    let (attachments, mut attachment_errors) = entry
        .attachment_spool
        .as_deref()
        .map(drain_attachment_spool)
        .unwrap_or_default();
    attachment_errors.extend(entry.attachment_channel_error.clone());
    let output = entry
        .output
        .lock()
        .expect("native process output lock poisoned");
    let status = entry
        .status
        .lock()
        .expect("native process status lock poisoned")
        .clone();
    let changes = if status.running {
        Vec::new()
    } else {
        std::mem::take(
            &mut *entry
                .changes
                .lock()
                .expect("native process changes lock poisoned"),
        )
    };
    let (stdout, stdout_omitted_bytes) = output.stdout.render(max_output_tokens);
    let (stderr, stderr_omitted_bytes) = output.stderr.render(max_output_tokens);
    ProcessSnapshot {
        session_id: process_id,
        running: status.running,
        exit_code: status.exit_code,
        timed_out: status.timed_out,
        command: entry.command.clone(),
        cwd: entry.cwd.clone(),
        stdout,
        stderr,
        stdout_omitted_bytes,
        stderr_omitted_bytes,
        error: status.error,
        attachments,
        attachment_errors,
        changes,
    }
}

fn snapshot_output(
    entry: &ProcessEntry,
    max_output_tokens: usize,
    stdout: bool,
) -> (String, usize) {
    let output = entry
        .output
        .lock()
        .expect("native process output lock poisoned");
    if stdout {
        output.stdout.render(max_output_tokens)
    } else {
        output.stderr.render(max_output_tokens)
    }
}

async fn wait_for_process_finish(entry: &Arc<ProcessEntry>) {
    loop {
        if !entry
            .status
            .lock()
            .expect("native process status lock poisoned")
            .running
        {
            return;
        }
        let notified = entry.finished.notified();
        if !entry
            .status
            .lock()
            .expect("native process status lock poisoned")
            .running
        {
            return;
        }
        notified.await;
    }
}

fn runtime_process_status(status: &ProcessStatus) -> RuntimeProcessStatus {
    if status.timed_out {
        RuntimeProcessStatus::TimedOut
    } else if status.terminated {
        RuntimeProcessStatus::Terminated
    } else if status.error.is_some() {
        RuntimeProcessStatus::Failed
    } else {
        RuntimeProcessStatus::Exited
    }
}

async fn append_runtime_event(
    store: &dyn crate::SessionStore,
    session_id: Uuid,
    kind: SessionEventKind,
) -> Result<SessionEvent> {
    store.append(SessionEvent::new(session_id, 0, kind)).await
}

#[allow(clippy::too_many_arguments)]
async fn append_runtime_completed(
    store: &dyn crate::SessionStore,
    session_id: Uuid,
    process_id: Uuid,
    pid: u32,
    status: RuntimeProcessStatus,
    exit_code: Option<i32>,
    timed_out: bool,
    stdout: String,
    stderr: String,
    stdout_omitted_bytes: usize,
    stderr_omitted_bytes: usize,
    error: Option<String>,
    changes: Vec<CommandChange>,
) -> Result<SessionEvent> {
    append_runtime_event(
        store,
        session_id,
        SessionEventKind::RuntimeProcessCompleted {
            process_id,
            pid,
            status,
            exit_code,
            timed_out,
            stdout,
            stderr,
            stdout_omitted_bytes,
            stderr_omitted_bytes,
            error,
            changes,
        },
    )
    .await
}

#[derive(Debug, Clone)]
struct PersistedProcess {
    process_id: Uuid,
    pid: u32,
    output: ProcessOutput,
    completed: bool,
}

fn replay_process_events(events: &[SessionEvent]) -> HashMap<Uuid, PersistedProcess> {
    let mut processes = HashMap::new();
    for event in events {
        match &event.kind {
            SessionEventKind::RuntimeProcessStarted {
                process_id, pid, ..
            } => {
                processes.insert(
                    *process_id,
                    PersistedProcess {
                        process_id: *process_id,
                        pid: *pid,
                        output: ProcessOutput::default(),
                        completed: false,
                    },
                );
            }
            SessionEventKind::RuntimeProcessOutput {
                process_id, chunk, ..
            } => {
                if let Some(process) = processes.get_mut(process_id)
                    && !process.completed
                {
                    match &event.kind {
                        SessionEventKind::RuntimeProcessOutput {
                            stream: RuntimeProcessStream::Stdout,
                            ..
                        } => process.output.stdout.push(chunk.as_bytes()),
                        SessionEventKind::RuntimeProcessOutput {
                            stream: RuntimeProcessStream::Stderr,
                            ..
                        } => process.output.stderr.push(chunk.as_bytes()),
                        _ => unreachable!("matched runtime output event"),
                    }
                }
            }
            SessionEventKind::RuntimeProcessCompleted {
                process_id,
                pid,
                stdout,
                stderr,
                ..
            } => {
                let process = processes
                    .entry(*process_id)
                    .or_insert_with(|| PersistedProcess {
                        process_id: *process_id,
                        pid: *pid,
                        output: ProcessOutput::default(),
                        completed: false,
                    });
                process.pid = *pid;
                process.output.stdout = HeadTailBuffer::from_text(stdout);
                process.output.stderr = HeadTailBuffer::from_text(stderr);
                process.completed = true;
            }
            _ => {}
        }
    }
    processes
}

#[derive(Clone, Copy)]
enum OutputStream {
    Stdout,
    Stderr,
}

impl From<OutputStream> for RuntimeProcessStream {
    fn from(stream: OutputStream) -> Self {
        match stream {
            OutputStream::Stdout => Self::Stdout,
            OutputStream::Stderr => Self::Stderr,
        }
    }
}

async fn read_pipe<R>(
    mut reader: R,
    entry: Arc<ProcessEntry>,
    stream: OutputStream,
    journal: Option<mpsc::UnboundedSender<(RuntimeProcessStream, String)>>,
) where
    R: AsyncRead + Unpin,
{
    let mut buffer = [0_u8; 8 * 1024];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => {
                if matches!(stream, OutputStream::Stdout) {
                    let _ = entry
                        .updates
                        .send((entry.process_id, Some(buffer[..read].to_vec())));
                }
                let journal_chunk = {
                    let mut output = entry
                        .output
                        .lock()
                        .expect("native process output lock poisoned");
                    let journal_bytes = match stream {
                        OutputStream::Stdout => {
                            let keep = CAPTURE_BYTES
                                .saturating_sub(output.journaled_stdout_bytes)
                                .min(read);
                            output.journaled_stdout_bytes =
                                output.journaled_stdout_bytes.saturating_add(keep);
                            keep
                        }
                        OutputStream::Stderr => {
                            let keep = CAPTURE_BYTES
                                .saturating_sub(output.journaled_stderr_bytes)
                                .min(read);
                            output.journaled_stderr_bytes =
                                output.journaled_stderr_bytes.saturating_add(keep);
                            keep
                        }
                    };
                    match stream {
                        OutputStream::Stdout => output.stdout.push(&buffer[..read]),
                        OutputStream::Stderr => output.stderr.push(&buffer[..read]),
                    }
                    (journal_bytes > 0 && journal.is_some()).then(|| {
                        (
                            RuntimeProcessStream::from(stream),
                            String::from_utf8_lossy(&buffer[..journal_bytes]).into_owned(),
                        )
                    })
                };
                if let (Some(sender), Some(chunk)) = (journal.as_ref(), journal_chunk) {
                    let _ = sender.send(chunk);
                }
                entry.changed.notify_waiters();
            }
            Err(error) => {
                entry
                    .status
                    .lock()
                    .expect("native process status lock poisoned")
                    .error = Some(format!("failed to read process output: {error}"));
                entry.changed.notify_waiters();
                break;
            }
        }
    }
}

async fn journal_process_output(
    mut receiver: mpsc::UnboundedReceiver<(RuntimeProcessStream, String)>,
    entry: Arc<ProcessEntry>,
    store: Arc<dyn crate::SessionStore>,
) {
    let mut stdout = crate::secret_scrub::JournalOutputRedactor::default();
    let mut stderr = crate::secret_scrub::JournalOutputRedactor::default();
    loop {
        let (chunks, finished) = match receiver.recv().await {
            Some((stream, chunk)) => {
                let safe = match stream {
                    RuntimeProcessStream::Stdout => stdout.push(&chunk),
                    RuntimeProcessStream::Stderr => stderr.push(&chunk),
                };
                (vec![(stream, safe)], false)
            }
            None => (
                vec![
                    (RuntimeProcessStream::Stdout, stdout.finish()),
                    (RuntimeProcessStream::Stderr, stderr.finish()),
                ],
                true,
            ),
        };
        for (stream, chunk) in chunks {
            if chunk.is_empty() {
                continue;
            }
            if let Err(error) = append_runtime_event(
                store.as_ref(),
                entry.session_id,
                SessionEventKind::RuntimeProcessOutput {
                    process_id: entry.process_id,
                    stream,
                    chunk,
                },
            )
            .await
            {
                {
                    let mut status = entry
                        .status
                        .lock()
                        .expect("native process status lock poisoned");
                    if status.error.is_none() {
                        status.error = Some(format!("failed to journal process output: {error}"));
                    }
                }
                terminate_process_tree(entry.pid).await;
                return;
            }
        }
        if finished {
            break;
        }
    }
}

async fn supervise_process(
    mut child: tokio::process::Child,
    entry: Arc<ProcessEntry>,
    timeout: Duration,
    pipe_tasks: (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>),
    output_journal_task: Option<tokio::task::JoinHandle<()>>,
    journal: Option<std::sync::Arc<dyn crate::SessionStore>>,
    change_baseline: Option<CommandChangeBaseline>,
) {
    let (stdout_task, stderr_task) = pipe_tasks;
    let stdout_abort = stdout_task.abort_handle();
    let stderr_abort = stderr_task.abort_handle();
    let complete = async {
        let result = child.wait().await;
        entry.stdin.lock().await.take();
        // An escaped descendant can retain a pipe after the owned child exits.
        // Do not let that prevent cancellation or durable terminal publication.
        if tokio::time::timeout(Duration::from_secs(2), async {
            let _ = tokio::join!(stdout_task, stderr_task);
        })
        .await
        .is_err()
        {
            stdout_abort.abort();
            stderr_abort.abort();
            entry
                .status
                .lock()
                .expect("native process status lock poisoned")
                .error = Some(
                "output collection stopped: inherited pipes remained open after child exit".into(),
            );
        }
        // Preserve durable output-before-completion ordering, outside the
        // inherited-pipe deadline. A slow journal is not an open OS pipe.
        if let Some(task) = output_journal_task {
            let _ = task.await;
        }
        result
    };
    tokio::pin!(complete);
    let result = tokio::select! {
        biased;
        _ = entry.cancellation.cancelled() => {
            entry.status.lock().expect("native process status lock poisoned").terminated = true;
            let (_, result) = tokio::join!(terminate_process_tree(entry.pid), &mut complete);
            result
        }
        result = tokio::time::timeout(timeout, &mut complete) => match result {
            Ok(result) => result,
            Err(_) => {
                entry
                    .status
                    .lock()
                    .expect("native process status lock poisoned")
                    .timed_out = true;
                let (_, result) = tokio::join!(terminate_process_tree(entry.pid), &mut complete);
                result
            }
        },
    };
    if let Some(baseline) = change_baseline
        && let Ok(changes) = tokio::task::spawn_blocking(move || baseline.finish()).await
    {
        *entry
            .changes
            .lock()
            .expect("native process changes lock poisoned") = changes;
    }
    let (runtime_status, exit_code, timed_out, error) = {
        let mut status = entry
            .status
            .lock()
            .expect("native process status lock poisoned");
        match result {
            Ok(exit) => status.exit_code = exit.code(),
            Err(error) => status.error = Some(format!("failed to wait for process: {error}")),
        }
        (
            runtime_process_status(&status),
            status.exit_code,
            status.timed_out,
            status.error.clone(),
        )
    };
    let journal_error = if let Some(store) = journal.as_ref() {
        let (stdout, stdout_omitted_bytes) = snapshot_output(&entry, JOURNAL_OUTPUT_TOKENS, true);
        let (stderr, stderr_omitted_bytes) = snapshot_output(&entry, JOURNAL_OUTPUT_TOKENS, false);
        let changes = entry
            .changes
            .lock()
            .expect("native process changes lock poisoned")
            .clone();
        append_runtime_completed(
            store.as_ref(),
            entry.session_id,
            entry.process_id,
            entry.pid,
            runtime_status,
            exit_code,
            timed_out,
            stdout,
            stderr,
            stdout_omitted_bytes,
            stderr_omitted_bytes,
            error,
            changes,
        )
        .await
        .err()
    } else {
        None
    };
    {
        let mut status = entry
            .status
            .lock()
            .expect("native process status lock poisoned");
        if let Some(error) = journal_error {
            let message = format!("failed to journal process completion: {error}");
            tracing::warn!(process_id = %entry.process_id, %message);
            status.error = Some(match status.error.take() {
                Some(previous) => format!("{previous}; {message}"),
                None => message,
            });
        }
        status.running = false;
    }
    entry.changed.notify_waiters();
    let _ = entry.updates.send((entry.process_id, None));
    entry.finished.notify_waiters();
}

fn resolve_workdir(root: &Path, workdir: Option<&str>) -> Result<PathBuf> {
    let root = root.canonicalize().context("canonicalize workspace root")?;
    let candidate = match workdir {
        None | Some("") | Some(".") => root.clone(),
        Some(workdir) => {
            let workdir = Path::new(workdir);
            if workdir.is_absolute() {
                workdir.to_path_buf()
            } else {
                root.join(workdir)
            }
        }
    };
    let cwd = candidate
        .canonicalize()
        .with_context(|| format!("resolve workdir {}", candidate.display()))?;
    if !cwd.starts_with(&root) || !cwd.is_dir() {
        bail!("workdir must be an existing directory inside the workspace");
    }
    Ok(cwd)
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: signal zero performs no mutation and only probes process
    // existence/permission for the recorded process id.
    let result = unsafe { libc::kill(pid as i32, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn process_is_alive(pid: u32) -> bool {
    pid != 0
}

/// Environment variable naming the interpreter agent shell commands run under.
///
/// `[shell] command` in the agent config is published here when a session
/// starts; the variable is the per-process override for entry points that do
/// not read that config file.
pub const SHELL_ENV: &str = "BORG_AGENT_SHELL";

/// Environment variable that carries `[git] identity` from the CLI to a
/// session. It is an internal hand-off, not a user-facing switch: the config
/// setting is the one knob.
pub const GIT_IDENTITY_ENV: &str = "BORG_AGENT_GIT_IDENTITY";

/// The identity agent-authored commits are marked with, when an operator asked
/// for one. Unset (the default) applies nothing, so the commands a session
/// spawns run with the environment Borg itself inherited and git resolves the
/// user's own identity exactly as it does in an ordinary shell.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GitIdentity {
    name: String,
    email: String,
}

impl GitIdentity {
    /// `Name <email>`, the shape git itself accepts.
    fn parse(value: &str) -> Option<Self> {
        let start = value.rfind('<')?;
        let end = start + value[start..].find('>')?;
        let name = value[..start].trim();
        let email = value[start + 1..end].trim();
        let plausible = !name.is_empty()
            && email.contains('@')
            && !email.contains(['<', '>', ' '])
            && !email.starts_with('@')
            && !email.ends_with('@');
        plausible.then(|| Self {
            name: name.to_string(),
            email: email.to_string(),
        })
    }

    fn resolve() -> Option<Self> {
        Self::parse(&std::env::var(GIT_IDENTITY_ENV).ok()?)
    }

    /// Author and committer both, because a commit whose author and committer
    /// disagree is what a later rebase turns into a fake attribution.
    fn apply(&self, command: &mut Command) {
        command
            .env("GIT_AUTHOR_NAME", &self.name)
            .env("GIT_AUTHOR_EMAIL", &self.email)
            .env("GIT_COMMITTER_NAME", &self.name)
            .env("GIT_COMMITTER_EMAIL", &self.email);
    }
}

/// The command-line form an interpreter wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellFlavor {
    /// `sh` family: `bash`, `dash`, `zsh`, `ksh`, `fish`, and any name Borg
    /// does not recognize: `-c COMMAND`.
    Posix,
    /// PowerShell: `-NoProfile -Command COMMAND`.
    PowerShell,
    /// `cmd.exe`: `/D /S /C COMMAND`.
    Cmd,
}

impl ShellFlavor {
    fn of(program: &Path) -> Self {
        let name = program
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        match name.as_str() {
            "powershell" | "pwsh" => Self::PowerShell,
            "cmd" => Self::Cmd,
            _ => Self::Posix,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Posix => "posix",
            Self::PowerShell => "powershell",
            Self::Cmd => "cmd",
        }
    }
}

/// The interpreter agent shell commands run under.
#[derive(Debug, Clone)]
pub struct Shell {
    program: PathBuf,
    flavor: ShellFlavor,
}

impl Shell {
    /// Resolve the interpreter for agent commands: `BORG_AGENT_SHELL` (which
    /// carries an explicitly configured `[shell] command`), else bash when it
    /// is installed, else `/bin/sh` as the POSIX floor, else the platform
    /// default -- PowerShell and then `ComSpec` on Windows.
    ///
    /// `SHELL` is deliberately not consulted. It describes how the human talks
    /// to their terminal, not which dialect an agent should write: on a fish
    /// host it made every agent command a fish command, where `VAR=value`,
    /// heredocs, `$( )` in command position, and `<`/`>` are a different
    /// language. The model cannot see which shell it has, so each such failure
    /// reads as the model's own mistake and costs a turn.
    pub fn resolve() -> Self {
        let configured =
            std::env::var_os(SHELL_ENV).filter(|value| !value.to_string_lossy().trim().is_empty());
        let shell = Self::resolve_from(configured.as_deref(), std::env::var_os("PATH").as_deref());
        tracing::info!(
            program = %shell.program.display(),
            flavor = shell.flavor.as_str(),
            source = if configured.is_some() { SHELL_ENV } else { "default" },
            "agent shell resolved"
        );
        shell
    }

    fn resolve_from(configured: Option<&OsStr>, path: Option<&OsStr>) -> Self {
        if let Some(configured) = configured {
            let name = configured.to_string_lossy();
            let name = name.trim();
            if !name.is_empty() {
                match Self::locate_in(name, path) {
                    Some(program) => return Self::installed(program),
                    // A shell that is not installed must not be chosen, and the
                    // choice must not be silent either: say which shell the
                    // commands will actually run under.
                    None => tracing::warn!(
                        variable = SHELL_ENV,
                        shell = name,
                        "the configured agent shell is not installed; agent commands run under the default shell"
                    ),
                }
            }
        }
        Self::installed(default_shell_program(path))
    }

    fn installed(program: PathBuf) -> Self {
        Self {
            flavor: ShellFlavor::of(&program),
            program,
        }
    }

    /// Where `program` is installed, if it is: an explicit path that exists, or
    /// a name found on `PATH`.
    ///
    /// `[shell] command` validation goes through this, so a shell a session
    /// could find is never rejected at startup, and a shell the CLI accepts is
    /// never unavailable to a session.
    pub fn locate(program: &str) -> Option<PathBuf> {
        Self::locate_in(program.trim(), std::env::var_os("PATH").as_deref())
    }

    fn locate_in(program: &str, path: Option<&OsStr>) -> Option<PathBuf> {
        if program.is_empty() {
            return None;
        }
        let candidate = Path::new(program);
        if candidate.is_absolute() || program.contains(std::path::MAIN_SEPARATOR) {
            return is_executable_file(candidate).then(|| candidate.to_path_buf());
        }
        let names: Vec<String> = if cfg!(windows) {
            vec![format!("{program}.exe"), program.to_string()]
        } else {
            vec![program.to_string()]
        };
        for directory in std::env::split_paths(path?) {
            if directory.as_os_str().is_empty() {
                continue;
            }
            for name in &names {
                let candidate = directory.join(name);
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
        None
    }

    /// Start `command` the way this interpreter understands it. Each family
    /// gets its own form; a flag one family understands is not passed to
    /// another.
    fn command(&self, command: &str) -> Command {
        let mut process = Command::new(&self.program);
        match self.flavor {
            ShellFlavor::Posix if self.sh_syntax() => {
                process
                    .args(["-c", SHELL_COMMAND_BOOTSTRAP])
                    .env(SHELL_COMMAND_ENV, command);
            }
            ShellFlavor::Posix => {
                process.args(["-c", command]);
            }
            ShellFlavor::PowerShell => {
                process.args(["-NoProfile", "-Command", command]);
            }
            ShellFlavor::Cmd => {
                process.args(["/D", "/S", "/C", command]);
            }
        };
        process
    }

    /// An `sh`-syntax shell, which can take its command from the environment.
    fn sh_syntax(&self) -> bool {
        self.program
            .file_stem()
            .and_then(OsStr::to_str)
            .is_some_and(|name| {
                matches!(
                    name,
                    "bash" | "sh" | "dash" | "zsh" | "ksh" | "mksh" | "ash"
                )
            })
    }
}

/// An `sh`-syntax shell gets its command in this variable, never in its argv.
/// `pkill -f` and `pgrep -f` match a process's command line, so a command such as
/// `pkill -f my-server` used to match (and kill) the agent's own shell, whose
/// `-c` argument carried that very text. The bootstrap takes the command out of
/// the environment before running it, so the command's children do not inherit it.
const SHELL_COMMAND_ENV: &str = "BORG_SHELL_COMMAND";
const SHELL_COMMAND_BOOTSTRAP: &str =
    "__borg_command=$BORG_SHELL_COMMAND; unset BORG_SHELL_COMMAND; eval \"$__borg_command\"";

/// The default chain: bash when it is installed, else `/bin/sh` as the POSIX
/// floor, else the platform default. Bash is preferred for the dialect an agent
/// writes, never assumed to exist.
fn default_shell_program(path: Option<&OsStr>) -> PathBuf {
    if cfg!(windows) {
        for candidate in ["pwsh", "powershell"] {
            if let Some(program) = Shell::locate_in(candidate, path) {
                return program;
            }
        }
        std::env::var_os("ComSpec")
            .map(PathBuf::from)
            .filter(|program| !program.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from("cmd.exe"))
    } else {
        Shell::locate_in("bash", path).unwrap_or_else(|| PathBuf::from("/bin/sh"))
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(unix)]
pub(crate) async fn terminate_process_tree(pid: u32) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    #[cfg(target_os = "linux")]
    let descendants = process_descendants(pid);
    terminate_process_tree_now(pid);
    #[cfg(target_os = "linux")]
    signal_descendants(&descendants, libc::SIGTERM);
    let deadline = Instant::now() + Duration::from_millis(750);
    while process_group_is_alive(pid) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    #[cfg(target_os = "linux")]
    signal_descendants(&descendants, libc::SIGKILL);
    if process_group_is_alive(pid) {
        force_kill_process_tree_now(pid);
    }
}

#[cfg(unix)]
fn process_group_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: signal zero checks whether the isolated child process group still
    // exists without changing it. EPERM also proves that the group is alive.
    let result = unsafe { libc::kill(-(pid as i32), 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
pub(crate) async fn terminate_process_tree(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
}

#[cfg(unix)]
fn terminate_process_tree_now(pid: u32) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    // SAFETY: the process was spawned into its own process group with this id.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGTERM);
    }
}

#[cfg(unix)]
pub(crate) fn force_kill_process_tree_now(pid: u32) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    #[cfg(target_os = "linux")]
    let descendants = process_descendants(pid);
    // SAFETY: the caller retains the id of a child spawned as its own group leader.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
    #[cfg(target_os = "linux")]
    signal_descendants(&descendants, libc::SIGKILL);
}

#[cfg(target_os = "linux")]
fn process_descendants(pid: u32) -> Vec<u32> {
    let mut pending = vec![pid];
    let mut descendants = Vec::new();
    while let Some(parent) = pending.pop() {
        let path = format!("/proc/{parent}/task/{parent}/children");
        if let Ok(children) = std::fs::read_to_string(path) {
            for child in children
                .split_whitespace()
                .filter_map(|pid| pid.parse::<u32>().ok())
            {
                descendants.push(child);
                pending.push(child);
            }
        }
    }
    descendants
}

#[cfg(target_os = "linux")]
fn signal_descendants(descendants: &[u32], signal: i32) {
    for &pid in descendants {
        if pid <= i32::MAX as u32 {
            // SAFETY: these PIDs were descendants of the process we own.
            unsafe { libc::kill(pid as i32, signal) };
        }
    }
}

#[cfg(windows)]
pub(crate) fn force_kill_process_tree_now(pid: u32) {
    terminate_process_tree_now(pid);
}

#[cfg(windows)]
fn terminate_process_tree_now(pid: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SessionStore;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex, OnceLock};

    #[test]
    fn head_tail_output_preserves_the_failure_tail() {
        let mut output = HeadTailBuffer::default();
        output.push(&vec![b'x'; CAPTURE_BYTES]);
        output.push(b"fatal: final failure");
        let (text, omitted) = output.render(100);
        assert!(omitted > 0);
        assert!(text.starts_with('x'));
        assert!(text.ends_with("fatal: final failure"));
    }

    #[test]
    fn render_redacts_secrets_before_they_reach_the_model_or_journal() {
        let output = HeadTailBuffer::from_text(
            "printing token\nghp_0123456789abcdefghijklmnopqrstuvwxyzAB\ndone",
        );
        let (text, _) = output.render(100);
        assert!(!text.contains("ghp_0123456789"));
        assert!(text.contains("[redacted:github-token]"));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn process_can_background_poll_and_receive_stdin() {
        let root = tempfile::tempdir().expect("workspace");
        let manager = ProcessManager::default();
        let owner = Uuid::new_v4();
        let first = manager
            .exec(
                owner,
                root.path(),
                "read line; printf 'got:%s\\n' \"$line\"".to_string(),
                None,
                Some(5),
                Some(1_000),
                10_000,
                None,
            )
            .await
            .expect("spawn");
        assert!(first.running);
        let mut completed = manager
            .write_stdin(
                owner,
                first.session_id,
                Some("hello\n"),
                false,
                Some(2_000),
                Some(1_000),
            )
            .await
            .expect("write stdin");
        for _ in 0..10 {
            if !completed.running {
                break;
            }
            completed = manager
                .write_stdin(owner, first.session_id, None, false, Some(250), Some(1_000))
                .await
                .expect("poll");
        }
        assert!(!completed.running);
        assert_eq!(completed.exit_code, Some(0));
        assert!(
            completed.stdout.contains("got:hello"),
            "unexpected process result: {completed:?}"
        );
    }

    /// The reported patch must be the command's delta, even when another
    /// agent left the same file dirty before this process started. A running
    /// snapshot must not publish the patch before the command is finished.
    #[tokio::test]
    #[cfg(unix)]
    async fn background_command_reports_edits_to_clean_and_already_dirty_files() {
        let root = tempfile::tempdir().expect("workspace");
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(root.path())
                    .status()
                    .expect("git")
                    .success(),
                "git {args:?}"
            );
        };
        git(&["init", "-q"]);
        std::fs::write(root.path().join("dirty.rs"), "one\n").expect("dirty seed");
        std::fs::write(root.path().join("clean.rs"), "start\n").expect("clean seed");
        git(&["add", "--all"]);
        git(&[
            "-c",
            "user.name=Borg Test",
            "-c",
            "user.email=borg@example.invalid",
            "commit",
            "-qm",
            "initial",
        ]);
        std::fs::write(root.path().join("dirty.rs"), "one\npending\n").expect("earlier edit");

        let manager = ProcessManager::default();
        let owner = Uuid::new_v4();
        let first = manager
            .exec(
                owner,
                root.path(),
                "printf 'new\\n' >> dirty.rs; printf 'change\\n' >> clean.rs; read done"
                    .to_string(),
                None,
                Some(5),
                Some(100),
                10_000,
                None,
            )
            .await
            .expect("spawn");
        assert!(first.running);
        assert!(first.changes.is_empty());
        let completed = manager
            .write_stdin(
                owner,
                first.session_id,
                Some("\n"),
                false,
                Some(2_000),
                Some(100),
            )
            .await
            .expect("complete");
        assert!(!completed.running, "{completed:?}");
        assert_eq!(completed.changes.len(), 2, "{completed:?}");
        let dirty = completed
            .changes
            .iter()
            .find(|change| change.path == "dirty.rs")
            .expect("dirty file change");
        assert!(dirty.diff.contains("+new"), "{}", dirty.diff);
        assert!(!dirty.diff.contains("+pending"), "{}", dirty.diff);
        let clean = completed
            .changes
            .iter()
            .find(|change| change.path == "clean.rs")
            .expect("clean file change");
        assert!(clean.diff.contains("+change"), "{}", clean.diff);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn process_inherits_explicit_session_capabilities() {
        let root = tempfile::tempdir().expect("workspace");
        let manager = ProcessManager::default();
        let environment = BTreeMap::from([(
            "BORG_AGENT_TOOL_SOCKET".to_string(),
            "/tmp/borg-session.sock".to_string(),
        )]);
        let result = manager
            .exec_with_environment(
                Uuid::new_v4(),
                root.path(),
                "printf %s \"$BORG_AGENT_TOOL_SOCKET\"".to_string(),
                None,
                Some(2_000),
                Some(100),
                10_000,
                None,
                &environment,
            )
            .await
            .expect("command");

        assert_eq!(result.stdout, "/tmp/borg-session.sock");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn stopping_a_session_reaps_its_background_processes() {
        let root = tempfile::tempdir().expect("workspace");
        let manager = ProcessManager::default();
        let owner = Uuid::new_v4();
        let parent = CancellationToken::new();
        let process = manager
            .exec_with_cancel(
                owner,
                root.path(),
                "exec /bin/sh -c 'sleep 30 &'".to_string(),
                None,
                Some(1),
                Some(100),
                60_000,
                None,
                parent.clone(),
            )
            .await
            .expect("spawn");
        let entry = manager.entry(owner, process.session_id).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while unsafe { libc::kill(entry.pid as i32, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the shell must exit while its child retains the output pipe");
        let other_owner = Uuid::new_v4();
        let unrelated = manager
            .exec_with_cancel(
                other_owner,
                root.path(),
                "sleep 30".into(),
                None,
                Some(1),
                Some(100),
                60_000,
                None,
                parent.clone(),
            )
            .await
            .unwrap();
        assert!(process.running);
        manager.terminate_session(owner).await.unwrap();
        assert!(manager.entry(owner, process.session_id).is_err());
        assert!(!parent.is_cancelled());
        assert!(
            manager
                .write_stdin(
                    other_owner,
                    unrelated.session_id,
                    None,
                    false,
                    Some(0),
                    None
                )
                .await
                .unwrap()
                .running
        );
        manager.terminate_session(other_owner).await.unwrap();
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn session_cleanup_waits_for_journaling_and_propagates_failure() {
        for fail_journal in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
            let owner = Uuid::new_v4();
            store.create_session(owner).await.unwrap();
            let manager = ProcessManager::default();
            let process = manager
                .exec(
                    owner,
                    root.path(),
                    "sleep 30".into(),
                    None,
                    Some(1),
                    Some(100),
                    60_000,
                    Some(Arc::new(store.clone()) as Arc<dyn SessionStore>),
                )
                .await
                .unwrap();
            let entry = manager.entry(owner, process.session_id).unwrap();
            let transaction = if fail_journal {
                store.pool().close().await;
                None
            } else {
                Some({
                    let mut transaction = store.pool().begin().await.unwrap();
                    sqlx::query("lock table session_events in share mode")
                        .execute(&mut *transaction)
                        .await
                        .unwrap();
                    transaction
                })
            };
            let stop_manager = manager.clone();
            let first = tokio::spawn(async move { stop_manager.terminate_session(owner).await });
            if let Some(transaction) = transaction {
                tokio::time::timeout(Duration::from_secs(3), async {
                    while unsafe { libc::kill(entry.pid as i32, 0) } == 0 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("cleanup must reap the child before waiting for its journal");
                assert!(!first.is_finished());
                assert!(manager.entry(owner, process.session_id).is_ok());
                let stop_manager = manager.clone();
                let mut second =
                    tokio::spawn(async move { stop_manager.terminate_session(owner).await });
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), &mut second)
                        .await
                        .is_err(),
                    "a concurrent stop must also wait for the terminal journal write"
                );
                transaction.rollback().await.unwrap();
                tokio::time::timeout(Duration::from_secs(3), second)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
            }
            let result = tokio::time::timeout(Duration::from_secs(3), first)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result.is_err(), fail_journal);
            assert!(manager.entry(owner, process.session_id).is_err());
            if !fail_journal {
                assert!(
                    store
                        .read(owner)
                        .await
                        .unwrap()
                        .iter()
                        .any(|event| matches!(
                            event.kind,
                            SessionEventKind::RuntimeProcessCompleted {
                                status: RuntimeProcessStatus::Terminated,
                                ..
                            }
                        ))
                );
            }
            scratch.discard().await;
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn background_cancellation_is_scoped_and_journaled() {
        let root = tempfile::tempdir().unwrap();
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let owner = Uuid::new_v4();
        store.create_session(owner).await.unwrap();
        let manager = ProcessManager::default();
        let cancel = CancellationToken::new();
        let scoped = manager
            .exec_with_cancel(
                owner,
                root.path(),
                "sleep 30".into(),
                None,
                Some(1),
                Some(100),
                60_000,
                Some(Arc::new(store.clone()) as Arc<dyn SessionStore>),
                cancel.clone(),
            )
            .await
            .unwrap();
        let unrelated = manager
            .exec(
                owner,
                root.path(),
                "sleep 30".into(),
                None,
                Some(1),
                Some(100),
                60_000,
                None,
            )
            .await
            .unwrap();
        assert!(scoped.running && unrelated.running);
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let events = store.events_after(owner, 0, 100).await.unwrap();
                if events.iter().any(|event| matches!(event.kind,
                    SessionEventKind::RuntimeProcessCompleted { process_id, status: RuntimeProcessStatus::Terminated, .. }
                    if process_id == scoped.session_id)) { break; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("background cancellation must reach its durable terminal event");
        assert!(
            manager
                .write_stdin(owner, unrelated.session_id, None, false, Some(1), Some(100))
                .await
                .unwrap()
                .running
        );
        manager.terminate_session(owner).await.unwrap();
        scratch.discard().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn dropping_command_startup_kills_the_unjournaled_process() {
        let root = tempfile::tempdir().unwrap();
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let owner = Uuid::new_v4();
        store.create_session(owner).await.unwrap();
        let transaction = {
            let mut transaction = store.pool().begin().await.unwrap();
            sqlx::query("lock table session_events in share mode")
                .execute(&mut *transaction)
                .await
                .unwrap();
            transaction
        };
        let manager = ProcessManager::default();
        let task_manager = manager.clone();
        let cwd = root.path().to_path_buf();
        let task = tokio::spawn(async move {
            task_manager
                .exec(
                    owner,
                    &cwd,
                    "/bin/sh -c 'echo $$ > startup.pid; exec sleep 30'".into(),
                    None,
                    Some(30_000),
                    Some(100),
                    60_000,
                    Some(Arc::new(store) as Arc<dyn SessionStore>),
                )
                .await
        });
        let pid: i32 = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(pid) = tokio::fs::read_to_string(root.path().join("startup.pid")).await
                    && let Ok(pid) = pid.trim().parse()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        transaction.rollback().await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while unsafe { libc::kill(pid, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("aborted startup must reap its child");
        assert!(manager.inner.processes.lock().unwrap().is_empty());
        scratch.discard().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn cancellable_process_execution_reaps_the_workflow_child() {
        for fail_journal in [false, true] {
            let root = tempfile::tempdir().expect("workspace");
            let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
            let manager = ProcessManager::default();
            let owner = Uuid::new_v4();
            store.create_session(owner).await.unwrap();
            let cancel = CancellationToken::new();
            let task_manager = manager.clone();
            let task_cancel = cancel.clone();
            let task_store = store.clone();
            let task = tokio::spawn(async move {
                task_manager
                    .exec_with_cancel(
                        owner,
                        root.path(),
                        "sleep 30".to_string(),
                        None,
                        Some(30_000),
                        Some(100),
                        60_000,
                        Some(Arc::new(task_store) as Arc<dyn SessionStore>),
                        task_cancel,
                    )
                    .await
            });
            tokio::time::timeout(Duration::from_secs(3), async {
                while store.read(owner).await.unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("process start must be journaled before cancellation");
            if fail_journal {
                store.pool().close().await;
            }
            cancel.cancel();
            let error = tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .expect("cancellation completes")
                .expect("process task")
                .expect_err("cancelled process must not return a snapshot");
            assert!(error.to_string().contains("cancelled"));
            if fail_journal {
                assert!(error.to_string().contains("cleanup failed"));
                assert!(
                    manager.terminate_session(owner).await.is_err(),
                    "cancellation must preserve its journal failure for session cleanup"
                );
            }
            assert!(
                manager
                    .inner
                    .processes
                    .lock()
                    .expect("process registry lock")
                    .values()
                    .all(|entry| entry.session_id != owner)
            );
            scratch.discard().await;
        }
    }

    #[tokio::test]
    #[ignore = "explicit native process cancellation performance gate"]
    #[cfg(unix)]
    async fn responsive_process_cancellation_profile() {
        let root = tempfile::tempdir().expect("workspace");
        let manager = ProcessManager::default();
        let owner = Uuid::new_v4();
        let cancel = CancellationToken::new();
        let task_manager = manager.clone();
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            task_manager
                .exec_with_cancel(
                    owner,
                    root.path(),
                    "sleep 30".to_string(),
                    None,
                    Some(30_000),
                    Some(100),
                    60_000,
                    None,
                    task_cancel,
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;

        let started = std::time::Instant::now();
        cancel.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("cancellation completes")
            .expect("process task")
            .expect_err("cancelled process must not return a snapshot");
        let elapsed = started.elapsed();
        eprintln!("native process cancellation: {elapsed:?}");

        assert!(error.to_string().contains("cancelled"));
        assert!(
            elapsed < Duration::from_millis(200),
            "native process cancellation exceeded 200 ms: {elapsed:?}"
        );
        assert!(
            manager
                .inner
                .processes
                .lock()
                .expect("process registry lock")
                .values()
                .all(|entry| entry.session_id != owner)
        );
    }

    #[test]
    fn replay_process_events_keeps_running_processes_recoverable() {
        let session_id = Uuid::new_v4();
        let process_id = Uuid::new_v4();
        let events = vec![
            SessionEvent::new(
                session_id,
                1,
                SessionEventKind::RuntimeProcessStarted {
                    process_id,
                    pid: 42,
                    command: "sleep 30".to_string(),
                    cwd: "/workspace".into(),
                    tool_call_id: None,
                },
            ),
            SessionEvent::new(
                session_id,
                2,
                SessionEventKind::RuntimeProcessOutput {
                    process_id,
                    stream: RuntimeProcessStream::Stdout,
                    chunk: "still running\n".to_string(),
                },
            ),
        ];
        let processes = replay_process_events(&events);
        let process = processes.get(&process_id).expect("running process");
        assert!(!process.completed);
        let (output, _) = process.output.stdout.render(100);
        assert_eq!(output, "still running\n");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn completed_processes_are_durably_journaled_before_poll_returns() {
        let directory = tempfile::tempdir().expect("database directory");
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let session_id = Uuid::new_v4();
        store.create_session(session_id).await.expect("session");
        let manager = ProcessManager::default();
        let result = manager
            .exec(
                session_id,
                directory.path(),
                "printf 'hello\n'; printf 'sk-proj-abcdefghijkl'; printf 'mnopqrstuvwxyz0123456789\n'; printf 'warning' >&2".to_string(),
                None,
                Some(2_000),
                Some(1_000),
                10_000,
                Some(Arc::new(store.clone()) as Arc<dyn SessionStore>),
            )
            .await
            .expect("command");
        assert!(!result.running);
        let events = store.read(session_id).await.expect("journal");
        assert!(result.stdout.contains("[redacted:openai-key]"));
        assert!(
            !serde_json::to_string(&events)
                .unwrap()
                .contains("sk-proj-abcdefghijklmnopqrstuvwxyz0123456789")
        );
        assert!(matches!(
            events.first().map(|event| &event.kind),
            Some(SessionEventKind::RuntimeProcessStarted { .. })
        ));
        assert!(events.iter().any(|event| matches!(
            event.kind,
            SessionEventKind::RuntimeProcessOutput {
                stream: RuntimeProcessStream::Stdout,
                ..
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event.kind,
            SessionEventKind::RuntimeProcessOutput {
                stream: RuntimeProcessStream::Stderr,
                ..
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event.kind,
            SessionEventKind::RuntimeProcessCompleted {
                status: RuntimeProcessStatus::Exited,
                ..
            }
        )));
        scratch.discard().await;
    }

    // Failure mode: watch stop used a short exec snapshot and could report
    // failure before command shutdown settled. Check confirmed termination and
    // the session boundary without weakening the separate ordinary poll API.
    #[tokio::test]
    #[cfg(unix)]
    async fn confirmed_watch_termination_is_owned_and_terminal() {
        let root = tempfile::tempdir().unwrap();
        let owner = Uuid::new_v4();
        let manager = ProcessManager::default();
        let command = manager
            .exec(
                owner,
                root.path(),
                "exec /bin/sh -c 'read reply'".into(),
                None,
                Some(1),
                Some(100),
                60_000,
                None,
            )
            .await
            .unwrap();
        assert!(command.running);
        assert!(
            manager
                .terminate_and_wait(Uuid::new_v4(), command.session_id)
                .await
                .is_err()
        );
        assert!(
            manager
                .write_stdin(owner, command.session_id, None, false, Some(0), Some(100))
                .await
                .unwrap()
                .running
        );
        manager
            .terminate_and_wait(owner, command.session_id)
            .await
            .unwrap();
        let terminal = manager
            .write_stdin(owner, command.session_id, None, false, Some(0), Some(100))
            .await
            .unwrap();
        assert!(!terminal.running);
        // Repeated stop is idempotent after the terminal result is retired.
        manager
            .terminate_and_wait(owner, command.session_id)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn completion_poll_waits_for_journal_or_reports_its_failure() {
        for fail_journal in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
            let owner = Uuid::new_v4();
            store.create_session(owner).await.unwrap();
            let manager = ProcessManager::default();
            let initial = manager
                .exec(
                    owner,
                    directory.path(),
                    "exec /bin/sh -c 'read reply'".into(),
                    None,
                    Some(1),
                    Some(100),
                    10_000,
                    Some(Arc::new(store.clone()) as Arc<dyn SessionStore>),
                )
                .await
                .unwrap();
            assert!(initial.running);
            let entry = manager.entry(owner, initial.session_id).unwrap();
            let transaction = if fail_journal {
                store.pool().close().await;
                None
            } else {
                Some({
                    let mut transaction = store.pool().begin().await.unwrap();
                    sqlx::query("lock table session_events in share mode")
                        .execute(&mut *transaction)
                        .await
                        .unwrap();
                    transaction
                })
            };
            manager
                .write_stdin(
                    owner,
                    initial.session_id,
                    Some("done\n"),
                    false,
                    Some(0),
                    None,
                )
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while entry.status.lock().unwrap().exit_code.is_none() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("command must exit independently of the journal write");
            if let Some(transaction) = transaction {
                let pending = manager
                    .write_stdin(owner, initial.session_id, None, false, Some(0), None)
                    .await
                    .unwrap();
                assert!(
                    pending.running,
                    "completion must not precede its journal write"
                );
                assert!(
                    !store
                        .read(owner)
                        .await
                        .unwrap()
                        .iter()
                        .any(|event| matches!(
                            event.kind,
                            SessionEventKind::RuntimeProcessCompleted { .. }
                        ))
                );
                transaction.rollback().await.unwrap();
            }
            tokio::time::timeout(Duration::from_secs(3), wait_for_process_finish(&entry))
                .await
                .unwrap();
            let completed = manager
                .write_stdin(owner, initial.session_id, None, false, Some(0), None)
                .await
                .unwrap();
            assert!(!completed.running);
            assert_eq!(completed.error.is_some(), fail_journal);
            if !fail_journal {
                assert!(
                    store
                        .read(owner)
                        .await
                        .unwrap()
                        .iter()
                        .any(|event| matches!(
                            event.kind,
                            SessionEventKind::RuntimeProcessCompleted { .. }
                        ))
                );
            }
            scratch.discard().await;
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn concurrent_processes_keep_session_ownership_and_output_separate() {
        let root = tempfile::tempdir().expect("workspace");
        let manager = ProcessManager::default();
        let owner = Uuid::new_v4();
        let (left, right) = tokio::join!(
            manager.exec(
                owner,
                root.path(),
                "printf left".to_string(),
                None,
                Some(2_000),
                Some(100),
                10_000,
                None,
            ),
            manager.exec(
                owner,
                root.path(),
                "printf right".to_string(),
                None,
                Some(2_000),
                Some(100),
                10_000,
                None,
            ),
        );
        let left = left.expect("left command");
        let right = right.expect("right command");
        assert!(!left.running);
        assert!(!right.running);
        assert_eq!(left.stdout, "left");
        assert_eq!(right.stdout, "right");
        assert_ne!(left.session_id, right.session_id);
    }

    #[tokio::test]
    async fn postgres_recovery_is_idempotent_for_an_orphaned_process() {
        let directory = tempfile::tempdir().expect("database directory");
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let session_id = Uuid::new_v4();
        let process_id = Uuid::new_v4();
        store.create_session(session_id).await.expect("session");
        store
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::RuntimeProcessStarted {
                    process_id,
                    pid: 0,
                    command: "sleep 30".to_string(),
                    cwd: directory.path().to_path_buf(),
                    tool_call_id: None,
                },
            ))
            .await
            .expect("start journal");

        let manager = ProcessManager::default();
        manager
            .recover_session(session_id, Arc::new(store.clone()) as Arc<dyn SessionStore>)
            .await
            .expect("recover");
        manager
            .recover_session(session_id, Arc::new(store.clone()) as Arc<dyn SessionStore>)
            .await
            .expect("repeat recovery");

        let completions = store
            .read(session_id)
            .await
            .expect("read journal")
            .into_iter()
            .filter(|event| {
                matches!(
                    event.kind,
                    SessionEventKind::RuntimeProcessCompleted {
                        process_id: id,
                        status: RuntimeProcessStatus::Orphaned,
                        ..
                    } if id == process_id
                )
            })
            .count();
        assert_eq!(completions, 1);
        scratch.discard().await;
    }

    /// A real PNG, built here rather than checked in so the test carries its
    /// own fixture and can pick a size that matters. Stored (uncompressed)
    /// deflate blocks keep the encoder short; the result is a byte-exact,
    /// standards-valid PNG that any decoder opens.
    fn test_png(width: u32, height: u32) -> Vec<u8> {
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for byte in bytes {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = if crc & 1 == 0 {
                        crc >> 1
                    } else {
                        (crc >> 1) ^ 0xEDB8_8320
                    };
                }
            }
            !crc
        }
        fn adler32(bytes: &[u8]) -> u32 {
            let (mut low, mut high) = (1u32, 0u32);
            for byte in bytes {
                low = (low + u32::from(*byte)) % 65521;
                high = (high + low) % 65521;
            }
            (high << 16) | low
        }
        fn chunk(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut checked = kind.to_vec();
            checked.extend_from_slice(payload);
            let mut out = (payload.len() as u32).to_be_bytes().to_vec();
            out.extend_from_slice(&checked);
            out.extend_from_slice(&crc32(&checked).to_be_bytes());
            out
        }
        fn stored_zlib(raw: &[u8]) -> Vec<u8> {
            let mut out = vec![0x78, 0x01];
            let mut offset = 0;
            while offset < raw.len() {
                let len = (raw.len() - offset).min(0xFFFF);
                let final_block = offset + len == raw.len();
                out.push(u8::from(final_block));
                out.extend_from_slice(&(len as u16).to_le_bytes());
                out.extend_from_slice(&(!(len as u16)).to_le_bytes());
                out.extend_from_slice(&raw[offset..offset + len]);
                offset += len;
            }
            out.extend_from_slice(&adler32(raw).to_be_bytes());
            out
        }

        let mut scanlines = Vec::new();
        for y in 0..height {
            scanlines.push(0); // filter type: none
            for x in 0..width {
                scanlines.push((x % 256) as u8);
                scanlines.push((y % 256) as u8);
                scanlines.push(((x ^ y) % 256) as u8);
            }
        }
        let mut header = width.to_be_bytes().to_vec();
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB, no interlace
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(&chunk(b"IHDR", &header));
        png.extend_from_slice(&chunk(b"IDAT", &stored_zlib(&scanlines)));
        png.extend_from_slice(&chunk(b"IEND", b""));
        png
    }

    /// The regression this whole channel exists for.
    ///
    /// A screenshot taken by a child process used to reach the model as
    /// truncated base64 text: the bytes went out through stdout, and stdout is
    /// deliberately bounded, so `… bytes omitted …` landed in the middle of the
    /// image. Nothing downstream could recover it, and the failure was silent —
    /// the model just saw garbled text where a picture should be.
    ///
    /// Every cheaper test misses this. Unit tests over hand-written JSON pass
    /// today against the broken path, because the damage happens in the
    /// process boundary itself: the size of a real image against a real output
    /// budget. So this test insists on all three at once — a real child
    /// process, a real PNG larger than the entire stdout budget, and stdout
    /// genuinely overflowing at the same time — and then checks the bytes that
    /// come out the far end are the same bytes that went in.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_png_survives_the_shell_process_boundary_while_stdout_truncates() {
        use base64::Engine as _;

        let root = tempfile::tempdir().expect("workspace");
        let png = test_png(160, 160);
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
        // The image must be bigger than the text channel could ever carry, so
        // that surviving intact can only mean it bypassed that channel.
        let stdout_budget = 1_000 * 4;
        assert!(
            encoded.len() > stdout_budget * 4,
            "fixture is too small to prove anything: {} bytes",
            encoded.len()
        );
        let source = root.path().join("screenshot.png");
        std::fs::write(&source, &png).expect("write fixture");

        let manager = ProcessManager::default();
        let command = format!(
            // Exactly what a capability does: encode the image, hand it over
            // through the spool with a tmp-then-rename, and print only text.
            // The flood makes stdout overflow at the same time.
            "base64 < {source} | tr -d '\\n' \
             | sed 's/^/{{\"media_type\":\"image\\/png\",\"data_base64\":\"/; s/$/\"}}/' \
             > \"$BORG_ATTACHMENT_SPOOL/shot.tmp\" \
             && mv \"$BORG_ATTACHMENT_SPOOL/shot.tmp\" \"$BORG_ATTACHMENT_SPOOL/shot.json\" \
             && head -c 200000 /dev/zero | tr '\\0' 'x' \
             && printf 'done\\n'",
            source = source.display()
        );
        let snapshot = manager
            .exec(
                Uuid::new_v4(),
                root.path(),
                command,
                None,
                Some(20_000),
                Some(1_000),
                30_000,
                None,
            )
            .await
            .expect("spawn");

        assert_eq!(snapshot.exit_code, Some(0), "command failed: {snapshot:?}");
        assert!(
            snapshot.stdout_omitted_bytes > 0,
            "stdout did not overflow, so this run never exercised the hazard"
        );

        // 1. The image reached the snapshot as an image, not as text.
        assert_eq!(snapshot.attachments.len(), 1, "snapshot: {snapshot:?}");
        assert_eq!(snapshot.attachments[0].media_type, "image/png");
        let delivered = base64::engine::general_purpose::STANDARD
            .decode(&snapshot.attachments[0].data_base64)
            .expect("delivered image is valid base64");
        assert_eq!(
            delivered, png,
            "the delivered image is not byte-identical to the source PNG"
        );
        assert_eq!(&delivered[..8], b"\x89PNG\r\n\x1a\n");

        // 2. Its bytes never entered the text channel.
        assert!(!snapshot.stdout.contains(&encoded[..64]));

        // 3. The harness lifts it into a real typed provider attachment. This
        //    is the step that used to fail even with intact bytes, because the
        //    key was buried in a string inside `stdout` instead of sitting at
        //    the top level of the tool result.
        let result = serde_json::to_value(&snapshot).expect("serialize snapshot");
        assert!(result.get("borg_attachments").is_some());
        let (text, attachments) =
            crate::native_harness::split_tool_result_attachments(result.to_string());
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].data_base64, encoded);
        assert!(
            !text.contains(&encoded[..64]),
            "image base64 was left behind in the tool result text"
        );
    }

    #[test]
    fn a_spooled_image_is_delivered_exactly_once() {
        let spool = tempfile::tempdir().expect("spool");
        std::fs::write(
            spool.path().join("0001.json"),
            br#"{"media_type":"image/png","data_base64":"AAAA"}"#,
        )
        .expect("write attachment");

        assert_eq!(drain_attachment_spool(spool.path()).0.len(), 1);
        // A second read of a still-running session must not resend an image
        // the model has already been shown.
        assert!(drain_attachment_spool(spool.path()).0.is_empty());
    }

    #[test]
    fn a_half_written_image_is_never_delivered() {
        let spool = tempfile::tempdir().expect("spool");
        // A writer in the middle of `base64`-ing a screenshot: the bytes are
        // there, the rename has not happened, and reading now would hand the
        // model a corrupt image.
        std::fs::write(
            spool.path().join("0001.tmp"),
            br#"{"media_type":"image/png","data_base"#,
        )
        .expect("write partial");

        assert!(drain_attachment_spool(spool.path()).0.is_empty());
        assert!(
            spool.path().join("0001.tmp").exists(),
            "an in-flight write must be left alone, not deleted"
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn the_image_spool_is_removed_when_the_process_is_reaped() {
        let root = tempfile::tempdir().expect("workspace");
        let manager = ProcessManager::default();
        let snapshot = manager
            .exec(
                Uuid::new_v4(),
                root.path(),
                "printf %s \"$BORG_ATTACHMENT_SPOOL\"".to_string(),
                None,
                Some(20_000),
                Some(1_000),
                30_000,
                None,
            )
            .await
            .expect("spawn");
        assert!(!snapshot.running);
        let spool = PathBuf::from(snapshot.stdout.trim());
        assert!(
            spool.is_absolute(),
            "the child was not given a spool directory: {snapshot:?}"
        );
        // The entry is dropped when the finished process leaves the registry.
        for _ in 0..50 {
            if !spool.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!spool.exists(), "the spool outlived the process: {spool:?}");
    }

    /// A screenshot can show anything on the user's desktop, and the spool
    /// lives in a shared temporary directory.
    #[test]
    #[cfg(unix)]
    fn the_spool_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;

        let spool = create_attachment_spool(Uuid::new_v4()).expect("spool");
        let mode = std::fs::metadata(&spool)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "spool is readable by other users");
        let _ = std::fs::remove_dir_all(&spool);
    }

    /// Everything in the spool is chosen by the child process, so a link
    /// planted there must never make the runtime read an unrelated file and
    /// hand its contents to the model.
    #[test]
    #[cfg(unix)]
    fn a_symlink_in_the_spool_is_refused_and_reported() {
        let spool = tempfile::tempdir().expect("spool");
        // The target sits outside the spool, which is the point: a link is how
        // a child would try to make the runtime read, and hand to the model, a
        // file it was never given.
        let elsewhere = tempfile::tempdir().expect("elsewhere");
        let secret = elsewhere.path().join("secret.txt");
        std::fs::write(
            &secret,
            r#"{"media_type":"image/png","data_base64":"c3Vwb3Nlc2VjcmV0"}"#,
        )
        .expect("write target");
        std::os::unix::fs::symlink(&secret, spool.path().join("0001.json")).expect("symlink");

        let (attachments, errors) = drain_attachment_spool(spool.path());

        assert!(
            attachments.is_empty(),
            "followed a symlink out of the spool"
        );
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("not a regular file"), "{errors:?}");
        assert!(secret.exists(), "the link target must not be touched");
    }

    #[test]
    fn an_oversized_image_is_refused_with_a_visible_reason() {
        let spool = tempfile::tempdir().expect("spool");
        // Larger than the per-file bound, so it must never be read into memory.
        let bloated = vec![b'x'; (MAX_SPOOLED_ATTACHMENT_BYTES + 1) as usize];
        std::fs::write(spool.path().join("0001.json"), &bloated).expect("write");

        let (attachments, errors) = drain_attachment_spool(spool.path());

        assert!(attachments.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("exceeds"), "{errors:?}");
        // A refused image is still consumed, so it cannot reappear later
        // attached to an unrelated command.
        assert!(!spool.path().join("0001.json").exists());
    }

    /// The reason a refusal is reported at all: a screenshot that silently
    /// fails to arrive looks to the model exactly like a command that took no
    /// screenshot, and it will confidently describe something it cannot see.
    #[test]
    fn refusals_reach_the_model_through_the_snapshot() {
        let spool = tempfile::tempdir().expect("spool");
        std::fs::write(spool.path().join("0001.json"), b"not json at all").expect("write");

        let (_, errors) = drain_attachment_spool(spool.path());

        assert_eq!(errors.len(), 1);
        let snapshot = ProcessSnapshot {
            session_id: Uuid::new_v4(),
            running: false,
            exit_code: Some(0),
            timed_out: false,
            command: "borg call computer_use".to_string(),
            cwd: PathBuf::from("/tmp"),
            stdout: String::new(),
            stderr: String::new(),
            stdout_omitted_bytes: 0,
            stderr_omitted_bytes: 0,
            error: None,
            attachments: Vec::new(),
            attachment_errors: errors,
            changes: Vec::new(),
        };
        let result = serde_json::to_value(&snapshot).expect("serialize");
        assert!(
            result["attachment_errors"][0]
                .as_str()
                .is_some_and(|reason| reason.contains("not a valid image attachment")),
            "the model cannot see why the image is missing: {result}"
        );
    }

    /// The shell-first promise for an image that already exists on disk: a
    /// program hands the file over as-is, with no base64 and no JSON envelope,
    /// and the model is shown pixels. This is the path `borg image` rides on,
    /// and the one any script can use directly.
    #[tokio::test]
    #[cfg(unix)]
    async fn an_existing_png_file_is_delivered_by_copying_it_into_the_spool() {
        let root = tempfile::tempdir().expect("workspace");
        let png = test_png(64, 64);
        let source = root.path().join("existing.png");
        std::fs::write(&source, &png).expect("write fixture");

        let manager = ProcessManager::default();
        let snapshot = manager
            .exec(
                Uuid::new_v4(),
                root.path(),
                format!(
                    // Land on `.tmp`, then rename inside the spool. The spool
                    // is usually on a different filesystem from the source, so
                    // a direct move would be copy-then-unlink and the runtime
                    // could read a half-copied image.
                    "cp {source} \"$BORG_ATTACHMENT_SPOOL/shot.tmp\" \
                     && mv \"$BORG_ATTACHMENT_SPOOL/shot.tmp\" \"$BORG_ATTACHMENT_SPOOL/shot.png\"",
                    source = source.display()
                ),
                None,
                Some(20_000),
                Some(1_000),
                30_000,
                None,
            )
            .await
            .expect("spawn");

        assert_eq!(snapshot.exit_code, Some(0), "command failed: {snapshot:?}");
        assert!(snapshot.attachment_errors.is_empty(), "{snapshot:?}");
        assert_eq!(snapshot.attachments.len(), 1);
        assert_eq!(snapshot.attachments[0].media_type, "image/png");
        assert_eq!(
            snapshot.attachments[0].filename.as_deref(),
            Some("shot.png")
        );
        let delivered = base64::engine::general_purpose::STANDARD
            .decode(&snapshot.attachments[0].data_base64)
            .expect("base64");
        assert_eq!(delivered, png, "the delivered file is not the source file");
    }

    /// The file name is decoration; the bytes decide. A misnamed image that
    /// was forwarded on its extension would fail to decode at the provider,
    /// far from the cause.
    #[test]
    fn the_media_type_comes_from_content_not_from_the_file_name() {
        let spool = tempfile::tempdir().expect("spool");
        let mut jpeg = Vec::new();
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg),
                image::ImageFormat::Jpeg,
            )
            .expect("jpeg");
        std::fs::write(spool.path().join("0001.png"), &jpeg).expect("write");

        let (attachments, errors) = drain_attachment_spool(spool.path());

        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].media_type, "image/jpeg");
    }

    #[test]
    fn a_png_with_valid_chunks_but_invalid_pixels_is_refused() {
        let spool = tempfile::tempdir().expect("spool");
        let malformed = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAAC0lEQVR4nPvPwAAAAwABAIPJ7GsAAAAASUVORK5CYII=")
            .expect("base64");
        std::fs::write(spool.path().join("0001.png"), malformed).expect("write");

        let (attachments, errors) = drain_attachment_spool(spool.path());

        assert!(attachments.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("image cannot be decoded"), "{errors:?}");
    }

    #[test]
    fn a_file_that_is_not_an_image_is_refused_with_a_visible_reason() {
        let spool = tempfile::tempdir().expect("spool");
        // The realistic accident: something drops a log or a text file into
        // the channel. It must not reach the model as a broken image.
        std::fs::write(
            spool.path().join("0001.png"),
            b"#!/bin/sh\necho not an image\n",
        )
        .expect("write");

        let (attachments, errors) = drain_attachment_spool(spool.path());

        assert!(attachments.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].contains("not a PNG, JPEG, GIF, or WebP"),
            "{errors:?}"
        );
    }

    /// Base64 inflates by a third and the harness takes at most 6 MiB
    /// encoded, so a larger raw file is fitted under that rather than refused.
    #[test]
    fn an_oversized_image_file_is_fitted_instead_of_refused() {
        let spool = tempfile::tempdir().expect("spool");
        // Noise does not compress, so this PNG is well over the ceiling.
        let mut state = 1u32;
        let noise = image::RgbImage::from_fn(1600, 1400, |_, _| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [r, g, b, _] = state.to_le_bytes();
            image::Rgb([r, g, b])
        });
        let mut png = Vec::new();
        noise
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("png");
        assert!(png.len() as u64 > MAX_SPOOLED_IMAGE_BYTES);
        std::fs::write(spool.path().join("0001.png"), &png).expect("write");

        let (attachments, errors) = drain_attachment_spool(spool.path());

        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(attachments.len(), 1);
        assert!(attachments[0].data_base64.len() <= 6 * 1024 * 1024);
    }

    /// Envelopes and raw files share one spool, and a publish in progress is
    /// invisible whichever form it takes.
    #[test]
    fn envelopes_and_raw_files_coexist_and_in_flight_writes_are_ignored() {
        let spool = tempfile::tempdir().expect("spool");
        std::fs::write(
            spool.path().join("0001.json"),
            br#"{"media_type":"image/png","data_base64":"AAAA"}"#,
        )
        .expect("envelope");
        let mut gif = Vec::new();
        image::DynamicImage::new_rgba8(1, 1)
            .write_to(&mut std::io::Cursor::new(&mut gif), image::ImageFormat::Gif)
            .expect("gif");
        std::fs::write(spool.path().join("0002.gif"), gif).expect("raw");
        std::fs::write(
            spool.path().join("0003.tmp"),
            b"\x89PNG\r\n\x1a\nhalf written",
        )
        .expect("in flight");

        let (attachments, errors) = drain_attachment_spool(spool.path());

        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(attachments.len(), 2);
        assert_eq!(attachments[0].data_base64, "AAAA");
        assert_eq!(attachments[1].media_type, "image/gif");
        assert!(
            spool.path().join("0003.tmp").exists(),
            "an in-flight write was consumed"
        );
    }

    static ENV_TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    /// The two identity tests mutate process-global state and then await a
    /// spawn, so they serialize on an async lock rather than a std one.
    static IDENTITY_TEST_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

    fn stub_shell(directory: &Path, name: &str) -> PathBuf {
        let program = directory.join(name);
        std::fs::write(&program, "#!/bin/sh\n").expect("stub shell");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("stub shell is executable");
        program
    }

    /// The failure this protects: on a host without bash, choosing bash anyway
    /// turns every agent command into a spawn error. The default chain has to
    /// reach the POSIX floor instead.
    #[test]
    #[cfg(unix)]
    fn the_default_chain_prefers_bash_and_never_assumes_it_exists() {
        let with_bash = tempfile::tempdir().expect("path");
        let bash = stub_shell(with_bash.path(), "bash");

        let shell = Shell::resolve_from(None, Some(with_bash.path().as_os_str()));
        assert_eq!(shell.program, bash);
        assert_eq!(shell.flavor, ShellFlavor::Posix);

        let without_bash = tempfile::tempdir().expect("path");
        let shell = Shell::resolve_from(None, Some(without_bash.path().as_os_str()));
        assert_eq!(shell.program, Path::new("/bin/sh"));
        assert_eq!(shell.flavor, ShellFlavor::Posix);
    }

    /// The other half of the same failure: a configured shell that is not
    /// installed must not be chosen, and the substitution must not be silent.
    #[test]
    #[cfg(unix)]
    fn a_configured_shell_is_used_and_an_uninstalled_one_is_not_chosen() {
        let directory = tempfile::tempdir().expect("path");
        let fish = stub_shell(directory.path(), "fish");

        // Selecting fish explicitly is a user decision Borg honors, including
        // the dialect that comes with it.
        let shell =
            Shell::resolve_from(Some(OsStr::new("fish")), Some(directory.path().as_os_str()));
        assert_eq!(shell.program, fish);
        assert_eq!(shell.flavor, ShellFlavor::Posix);

        let empty = tempfile::tempdir().expect("path");
        let shell = Shell::resolve_from(
            Some(OsStr::new("definitely-not-a-shell")),
            Some(empty.path().as_os_str()),
        );
        assert_eq!(shell.program, Path::new("/bin/sh"));
    }

    /// The defect this replaces: `SHELL` names the human's interactive shell,
    /// so on a fish host every agent command ran under fish -- where
    /// `VAR=value`, heredocs, `$( )` in command position, and `<`/`>` are a
    /// different language -- and the model could not tell why its commands
    /// failed.
    #[test]
    #[cfg(unix)]
    fn the_users_interactive_shell_does_not_decide_the_agent_shell() {
        let _lock = ENV_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let previous_shell = std::env::var_os("SHELL");
        let previous_override = std::env::var_os(SHELL_ENV);
        // SAFETY: serialized by ENV_TEST_LOCK, which no other test reads these
        // two variables under.
        unsafe {
            std::env::set_var("SHELL", "/nonexistent/fish");
            std::env::remove_var(SHELL_ENV);
        }
        let default = Shell::resolve();
        // SAFETY: as above.
        unsafe { std::env::set_var(SHELL_ENV, "/bin/sh") };
        let overridden = Shell::resolve();
        // SAFETY: as above.
        unsafe {
            match previous_shell {
                Some(value) => std::env::set_var("SHELL", value),
                None => std::env::remove_var("SHELL"),
            }
            match previous_override {
                Some(value) => std::env::set_var(SHELL_ENV, value),
                None => std::env::remove_var(SHELL_ENV),
            }
        }

        assert_ne!(default.program, Path::new("/nonexistent/fish"));
        assert_eq!(default.flavor, ShellFlavor::Posix);
        assert_eq!(overridden.program, Path::new("/bin/sh"));
    }

    /// `pkill -f NAME` in a command used to kill the agent's own shell, whose
    /// argv carried the command's text and so NAME. The shell running a command
    /// must not have that command on its own command line.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn a_command_is_not_on_its_shells_command_line() {
        let marker = format!("borg-own-shell-{}", Uuid::new_v4());
        let output = Shell::installed(PathBuf::from("/bin/sh"))
            .command(&format!(
                "tr '\\0' ' ' < /proc/$$/cmdline; echo; echo ran {marker}"
            ))
            .output()
            .await
            .expect("sh");
        let text = String::from_utf8_lossy(&output.stdout);
        let (cmdline, rest) = text.split_once('\n').expect("two lines");
        assert!(
            rest.contains(&format!("ran {marker}")),
            "the command ran: {text}"
        );
        assert!(
            !cmdline.contains(&marker),
            "command text on the shell's argv: {cmdline}"
        );
    }

    /// Passing one shell a flag only another understands is the bug this
    /// guards: PowerShell has no `-c`, and `sh` has no `-NoProfile`.
    #[test]
    fn each_shell_family_gets_the_flags_it_understands() {
        // Host-native spellings: `Path::file_stem` is what maps a program to a
        // family, and it strips `.exe` on Windows.
        let cases: [(&str, ShellFlavor, &[&str]); 5] = [
            (
                "/bin/bash",
                ShellFlavor::Posix,
                &["-c", SHELL_COMMAND_BOOTSTRAP],
            ),
            ("/usr/bin/fish", ShellFlavor::Posix, &["-c", "echo hi"]),
            (
                "/usr/bin/sh",
                ShellFlavor::Posix,
                &["-c", SHELL_COMMAND_BOOTSTRAP],
            ),
            (
                "/usr/bin/pwsh",
                ShellFlavor::PowerShell,
                &["-NoProfile", "-Command", "echo hi"],
            ),
            (
                "/usr/bin/cmd",
                ShellFlavor::Cmd,
                &["/D", "/S", "/C", "echo hi"],
            ),
        ];
        for (program, flavor, expected) in cases {
            let shell = Shell::installed(PathBuf::from(program));
            assert_eq!(shell.flavor, flavor, "{program}");
            let arguments = shell
                .command("echo hi")
                .as_std()
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            assert_eq!(arguments, expected, "{program}");
        }
    }

    /// The default must override nothing: a session with no configured identity
    /// leaves the commands it spawns exactly the environment Borg inherited, so
    /// git resolves the user's own identity and a commit cannot be attributed
    /// to a name nobody chose.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_session_without_a_configured_identity_sets_no_identity() {
        // The sibling identity test publishes the carrier variable, so both
        // hold the same lock: without it this session could be built while that
        // one has an identity published.
        let _lock = IDENTITY_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let previous = std::env::var_os(GIT_IDENTITY_ENV);
        // SAFETY: serialized by IDENTITY_TEST_LOCK, which no other test reads
        // these variables under.
        unsafe { std::env::remove_var(GIT_IDENTITY_ENV) };
        let root = tempfile::tempdir().expect("workspace");
        let manager = ProcessManager::default();
        assert_eq!(manager.inner.identity, None);
        let result = manager
            .exec(
                Uuid::new_v4(),
                root.path(),
                "printf '%s|%s' \"$GIT_AUTHOR_NAME\" \"$GIT_COMMITTER_EMAIL\"".to_string(),
                None,
                Some(2_000),
                Some(100),
                10_000,
                None,
            )
            .await
            .expect("command");
        // Whatever the environment already had, Borg added no identity of its
        // own: the child sees the values it inherited, not one from Borg.
        let expected = format!(
            "{}|{}",
            std::env::var("GIT_AUTHOR_NAME").unwrap_or_default(),
            std::env::var("GIT_COMMITTER_EMAIL").unwrap_or_default()
        );
        // SAFETY: as above.
        unsafe {
            match previous {
                Some(value) => std::env::set_var(GIT_IDENTITY_ENV, value),
                None => std::env::remove_var(GIT_IDENTITY_ENV),
            }
        }
        assert_eq!(result.stdout, expected);
    }

    /// The other half: a configured identity must actually reach the commands a
    /// session spawns, or the opt-in would mark nothing.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_configured_identity_reaches_every_agent_command() {
        let _lock = IDENTITY_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let previous = std::env::var_os(GIT_IDENTITY_ENV);
        // SAFETY: serialized by IDENTITY_TEST_LOCK, which no other test reads
        // these variables under.
        unsafe { std::env::set_var(GIT_IDENTITY_ENV, "Borg Agent <agent@borg.local>") };
        let manager = ProcessManager::default();
        let root = tempfile::tempdir().expect("workspace");
        let command = "printf '%s|%s|%s|%s' \"$GIT_AUTHOR_NAME\" \"$GIT_AUTHOR_EMAIL\" \"$GIT_COMMITTER_NAME\" \"$GIT_COMMITTER_EMAIL\"";
        let result = manager
            .exec(
                Uuid::new_v4(),
                root.path(),
                command.to_string(),
                None,
                Some(2_000),
                Some(100),
                10_000,
                None,
            )
            .await
            .expect("command");
        // SAFETY: as above.
        unsafe {
            match previous {
                Some(value) => std::env::set_var(GIT_IDENTITY_ENV, value),
                None => std::env::remove_var(GIT_IDENTITY_ENV),
            }
        }
        assert_eq!(
            result.stdout,
            "Borg Agent|agent@borg.local|Borg Agent|agent@borg.local"
        );
    }

    #[test]
    fn git_identity_parsing_matches_the_shape_git_accepts() {
        let identity = GitIdentity::parse("Borg Agent <agent@borg.local>").expect("parses");
        assert_eq!(identity.name, "Borg Agent");
        assert_eq!(identity.email, "agent@borg.local");
        assert_eq!(
            GitIdentity::parse("  Sasha  <s@example.com>  ")
                .unwrap()
                .name,
            "Sasha"
        );
        for rejected in [
            "Borg Agent",
            "Borg Agent <agent@borg.local",
            "<agent@borg.local>",
            "Borg Agent <agent@>",
            "Borg Agent <borg.local>",
            "Borg Agent <a b@borg.local>",
        ] {
            assert!(GitIdentity::parse(rejected).is_none(), "{rejected}");
        }
    }
}
