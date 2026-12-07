//! Session-scoped language runtimes for model-facing programmatic work.
//!
//! The ordinary workflow runner deliberately starts a fresh external process
//! for every invocation.  That is the right default for replayable workflows,
//! but it is not a persistent control environment.  This module provides the
//! smaller, explicit primitive needed by a Prime/RLM-style session: one
//! trusted Python worker can retain its namespace across multiple executions
//! while Borg remains the authority for host effects.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use futures::stream::{FuturesUnordered, StreamExt};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use uuid::Uuid;

const MAX_CODE_BYTES: usize = 512 * 1024;
const MAX_RUNTIME_REQUEST_BYTES: usize = 1024 * 1024;
/// Model-visible budget for one execution result, in line with `exec`'s output
/// budget. Every byte stays in the transcript for the rest of the session, and
/// one printed screenshot dict (base64 PNG) once added 250k tokens and minutes
/// of time-to-first-token to every later request.
const MAX_RUNTIME_RESULT_BYTES: usize = 64 * 1024;
/// Hard ceiling on one protocol line from the worker. Results above
/// `MAX_RUNTIME_RESULT_BYTES` are truncated field by field rather than
/// discarded; only a line this large indicates a broken worker.
const MAX_RUNTIME_LINE_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_EXECUTION_TIMEOUT_MS: u64 = 30 * 60 * 1000;
const MAX_EXECUTION_TIMEOUT_MS: u64 = 30 * 60 * 1000;
const MAX_CONCURRENT_HOST_CALLS: usize = 64;

tokio::task_local! {
    // Host calls can re-enter execute_as through another tool. Refuse cycles
    // before taking the process lock, without cancelling the outer execution.
    static RUNTIME_HOST_CALL_CHAIN: Vec<Uuid>;
    // When the execution that issued the current host call times out.
    static RUNTIME_EXECUTION_DEADLINE: Instant;
}

/// Time left before the runtime execution that issued the current host call
/// times out. Outside a host call, `None`.
pub(crate) fn execution_time_left() -> Option<Duration> {
    RUNTIME_EXECUTION_DEADLINE
        .try_with(|deadline| deadline.saturating_duration_since(Instant::now()))
        .ok()
}

/// Host-only execution ancestry. Keep this with a validated originating
/// command, never deserialize it from code-authored socket arguments.
#[derive(Clone, Debug, Default)]
pub(crate) struct RuntimeHostCallChain(Vec<Uuid>);

pub(crate) fn capture_runtime_host_call_chain() -> RuntimeHostCallChain {
    RuntimeHostCallChain(
        RUNTIME_HOST_CALL_CHAIN
            .try_with(Clone::clone)
            .unwrap_or_default(),
    )
}

/// Restore the ancestry of a validated command in its new socket task. Also
/// retain any current ancestry so a nested dispatch cannot erase its caller.
pub(crate) fn with_runtime_host_call_chain<F: Future>(
    chain: RuntimeHostCallChain,
    execution: F,
) -> impl Future<Output = F::Output> {
    let mut current = capture_runtime_host_call_chain().0;
    for worker_id in chain.0 {
        if !current.contains(&worker_id) {
            current.push(worker_id);
        }
    }
    RUNTIME_HOST_CALL_CHAIN.scope(current, execution)
}

/// Capture ancestry before a watcher can move an execution's first poll (or
/// a suspended pre-execution await) into a new Tokio task.
pub(crate) fn inherit_runtime_host_call_chain<F: Future>(
    execution: F,
) -> impl Future<Output = F::Output> {
    with_runtime_host_call_chain(capture_runtime_host_call_chain(), execution)
}

/// The common host-call boundary exposed to persistent language workers.
///
/// The worker never receives Borg's database, filesystem, provider, or
/// process handles.  It asks the host to perform a named operation and gets a
/// bounded JSON value back instead.
#[async_trait]
pub(crate) trait RuntimeHost: Send + Sync {
    async fn call(&self, operation: &str, arguments: Value) -> Result<Value>;
    async fn output(&self, _output: String) {}
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PersistentRuntimeResult {
    pub runtime: &'static str,
    pub persistent: bool,
    pub recovered_from_manifest: bool,
    pub execution_count: u64,
    pub value: Value,
    pub stdout: String,
    pub stderr: String,
    /// The worker holding the namespace stopped since the previous call, so
    /// this call started a fresh one; `note` says why and when.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub namespace_reset: bool,
    /// Why this call did not run in the session's persistent namespace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

// A normal, protocol-complete user-code exception leaves the worker usable.
// Treating it as a transport failure discards the live namespace on every typo
// or failed Borg call, even though Python/Bun have returned to their read loop.
#[derive(Debug)]
struct RuntimeExecutionError(String);

impl std::fmt::Display for RuntimeExecutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for RuntimeExecutionError {}

/// Registry of runtimes owned by one Borg agent executor.
///
/// The registry is deliberately keyed by durable session id.  A native turn
/// creates a short-lived tool facade, but the kernel behind that facade stays
/// alive until the session stops.
#[derive(Clone, Default)]
pub(crate) struct PersistentRuntimeRegistry {
    desktop: Arc<Mutex<HashMap<Uuid, Arc<crate::computer_use::ComputerUse>>>>,
    python: Arc<Mutex<HashMap<Uuid, Arc<PersistentRuntimeWorker>>>>,
    bun: Arc<Mutex<HashMap<Uuid, Arc<PersistentRuntimeWorker>>>>,
}

impl PersistentRuntimeRegistry {
    pub(crate) async fn computer_use(&self, session_id: Uuid, arguments: Value) -> Result<Value> {
        let desktop = self
            .desktop
            .lock()
            .await
            .entry(session_id)
            .or_default()
            .clone();
        desktop.call(arguments).await
    }

    pub(crate) async fn stop_session(&self, session_id: Uuid) {
        let desktop = self.desktop.lock().await.remove(&session_id);
        if let Some(desktop) = desktop {
            desktop.stop().await;
        }
        for runtimes in [&self.python, &self.bun] {
            let runtime = runtimes.lock().await.remove(&session_id);
            if let Some(runtime) = runtime {
                runtime.stop().await;
            }
        }
    }

    pub(crate) async fn python_for_session(
        &self,
        session_id: Uuid,
        root: &Path,
        store: Option<std::sync::Arc<dyn crate::SessionStore>>,
    ) -> Arc<PersistentRuntimeWorker> {
        let mut runtimes = self.python.lock().await;
        runtimes
            .entry(session_id)
            .or_insert_with(|| {
                Arc::new(PersistentRuntimeWorker::for_python(
                    session_id,
                    root.to_path_buf(),
                    store,
                ))
            })
            .clone()
    }

    pub(crate) async fn bun_for_session(
        &self,
        session_id: Uuid,
        root: &Path,
        store: Option<std::sync::Arc<dyn crate::SessionStore>>,
    ) -> Arc<PersistentRuntimeWorker> {
        let mut runtimes = self.bun.lock().await;
        runtimes
            .entry(session_id)
            .or_insert_with(|| {
                Arc::new(PersistentRuntimeWorker::for_bun(
                    session_id,
                    root.to_path_buf(),
                    store,
                ))
            })
            .clone()
    }
}

pub(crate) struct PersistentRuntimeWorker {
    session_id: Uuid,
    root: PathBuf,
    store: Option<std::sync::Arc<dyn crate::SessionStore>>,
    worker_id: Uuid,
    runtime: &'static str,
    command: String,
    worker_source: &'static str,
    metadata: Mutex<RuntimeMetadata>,
    process: Mutex<Option<PythonProcess>>,
    /// The action (watch) job currently holding `process`, if it runs as one.
    active_job: std::sync::Mutex<Option<Uuid>>,
    /// Recorded synchronously if an in-flight execution future is dropped
    /// (for example when a turn task is aborted on interrupt) before async
    /// cleanup can update `metadata.namespace_lost`.
    dropped_namespace_lost: std::sync::Mutex<Option<String>>,
}

/// Ensures that if `execute_as` is dropped mid-request before the cancellation
/// branch runs, nested host calls see cancellation and the next call learns
/// that the live worker was killed and replaced.
struct InFlightExecution<'a> {
    dropped_namespace_lost: &'a std::sync::Mutex<Option<String>>,
    cancellation: tokio_util::sync::CancellationToken,
    armed: bool,
}

impl<'a> InFlightExecution<'a> {
    fn arm(
        dropped_namespace_lost: &'a std::sync::Mutex<Option<String>>,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> Self {
        Self {
            dropped_namespace_lost,
            cancellation,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InFlightExecution<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.cancellation.cancel();
            *self
                .dropped_namespace_lost
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(format!(
                "was stopped at {} (the call was cancelled)",
                now_utc()
            ));
        }
    }
}

/// Records the action job holding a worker's process lock for as long as it
/// holds it, so a later call can tell a backgrounded holder (which may run for
/// many minutes) from a sibling call in the same turn.
struct ActiveJob<'a>(&'a std::sync::Mutex<Option<Uuid>>);

impl<'a> ActiveJob<'a> {
    fn claim(slot: &'a std::sync::Mutex<Option<Uuid>>) -> Self {
        *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
            crate::watch::action_job_id();
        Self(slot)
    }
}

impl Drop for ActiveJob<'_> {
    fn drop(&mut self) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

#[derive(Default)]
struct RuntimeMetadata {
    manifest_activated: bool,
    recovered_from_manifest: bool,
    execution_count: u64,
    /// How the worker that held the live namespace stopped, until the next
    /// call has started a fresh one (restoring the latest checkpoint) and said so.
    namespace_lost: Option<String>,
}

struct PythonProcess {
    child: Child,
    group_pid: Option<u32>,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl PythonProcess {
    async fn stop(&mut self) {
        if let Some(pid) = self.group_pid {
            crate::native_process::terminate_process_tree(pid).await;
            let _ = self.child.kill().await;
            self.group_pid = None;
        }
    }
}

impl Drop for PythonProcess {
    fn drop(&mut self) {
        if let Some(pid) = self.group_pid {
            crate::native_process::force_kill_process_tree_now(pid);
        }
    }
}

impl PersistentRuntimeWorker {
    #[cfg(test)]
    fn new(root: PathBuf) -> Self {
        Self::for_python(Uuid::nil(), root, None)
    }

    fn for_python(
        session_id: Uuid,
        root: PathBuf,
        store: Option<std::sync::Arc<dyn crate::SessionStore>>,
    ) -> Self {
        Self::with_session(
            session_id,
            root,
            store,
            "python",
            python_command(),
            PYTHON_WORKER_SOURCE,
        )
    }

    fn for_bun(
        session_id: Uuid,
        root: PathBuf,
        store: Option<std::sync::Arc<dyn crate::SessionStore>>,
    ) -> Self {
        Self::with_session(
            session_id,
            root,
            store,
            "javascript",
            bun_command(),
            BUN_WORKER_SOURCE,
        )
    }

    fn with_session(
        session_id: Uuid,
        root: PathBuf,
        store: Option<std::sync::Arc<dyn crate::SessionStore>>,
        runtime: &'static str,
        command: String,
        worker_source: &'static str,
    ) -> Self {
        Self {
            session_id,
            root,
            store,
            worker_id: Uuid::new_v4(),
            runtime,
            command,
            worker_source,
            metadata: Mutex::new(RuntimeMetadata::default()),
            process: Mutex::new(None),
            active_job: std::sync::Mutex::new(None),
            dropped_namespace_lost: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn worker_id(&self) -> Uuid {
        self.worker_id
    }

    async fn activate_manifest(&self) -> Result<bool> {
        let mut metadata = self.metadata.lock().await;
        if metadata.manifest_activated {
            return Ok(metadata.recovered_from_manifest);
        }
        let recovered = if let Some(store) = &self.store {
            let activation = store
                .activate_runtime_manifest(
                    self.session_id,
                    self.runtime,
                    &self.root.to_string_lossy(),
                    &self.command,
                    self.worker_id,
                )
                .await?;
            metadata.execution_count = activation.manifest.execution_count;
            if activation.recovered_from_previous_worker {
                metadata.namespace_lost =
                    Some("stopped before this one started (Borg or the session restarted)".into());
            }
            activation.recovered_from_previous_worker
        } else {
            false
        };
        metadata.manifest_activated = true;
        metadata.recovered_from_manifest = recovered;
        Ok(recovered)
    }

    #[cfg(test)]
    pub(crate) async fn execute(
        &self,
        code: &str,
        timeout_ms: Option<u64>,
        host: Arc<dyn RuntimeHost>,
    ) -> Result<PersistentRuntimeResult> {
        self.execute_as(self.runtime, code, timeout_ms, host, None)
            .await
    }

    /// The background or foreground action job running in this worker now.
    pub(crate) fn active_job(&self) -> Option<Uuid> {
        *self
            .active_job
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn validate_request(
        &self,
        requested_runtime: &'static str,
        code: &str,
        cancellation: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<tokio_util::sync::CancellationToken> {
        self.ensure_not_reentrant()?;
        let cancellation = cancellation.unwrap_or_default();
        ensure!(
            !cancellation.is_cancelled(),
            "persistent runtime was cancelled before execution; this request did not run"
        );
        ensure!(
            (self.runtime == "python" && requested_runtime == "python")
                || (self.runtime == "javascript"
                    && matches!(requested_runtime, "javascript" | "typescript")),
            "runtime `{requested_runtime}` is incompatible with the persistent `{}` worker",
            self.runtime
        );
        ensure!(!code.trim().is_empty(), "runtime code is empty");
        ensure!(
            code.len() <= MAX_CODE_BYTES,
            "runtime code exceeds {MAX_CODE_BYTES} bytes"
        );
        ensure!(
            self.root.is_dir(),
            "runtime working directory does not exist"
        );
        Ok(cancellation)
    }

    /// Run `code` in a fresh, throwaway worker because `busy_job`, a job the
    /// model already let go to the background, holds this worker's namespace.
    /// Queueing behind it would stall every later call - including the
    /// `stop_watcher` that could end it - for as long as that job runs.
    pub(crate) async fn execute_beside(
        &self,
        requested_runtime: &'static str,
        code: &str,
        timeout_ms: Option<u64>,
        host: Arc<dyn RuntimeHost>,
        cancellation: Option<tokio_util::sync::CancellationToken>,
        busy_job: Uuid,
    ) -> Result<PersistentRuntimeResult> {
        let cancellation = self.validate_request(requested_runtime, code, cancellation)?;
        let timeout = Duration::from_millis(
            timeout_ms
                .unwrap_or(DEFAULT_EXECUTION_TIMEOUT_MS)
                .clamp(1, MAX_EXECUTION_TIMEOUT_MS),
        );
        let mut process =
            spawn_worker(&self.root, &self.command, self.worker_source, self.runtime)?;
        let cancel_on_drop = cancellation.clone().drop_guard();
        let request_id = Uuid::new_v4().to_string();
        let mut chain = RUNTIME_HOST_CALL_CHAIN
            .try_with(Clone::clone)
            .unwrap_or_default();
        chain.push(self.worker_id);
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(anyhow::anyhow!("runtime call was cancelled; execution may be partial and effects are not rolled back")),
            result = RUNTIME_HOST_CALL_CHAIN.scope(chain, execute_request(
                &mut process,
                &request_id,
                requested_runtime,
                code,
                timeout,
                None,
                host,
            )) => result,
        };
        process.stop().await;
        cancel_on_drop.disarm();
        let mut result = result?;
        result.persistent = false;
        result.execution_count = self.metadata.lock().await.execution_count;
        result.note = Some(format!(
            "The persistent {} namespace is busy with background job {busy_job}, so this call ran in a \
             fresh temporary worker: variables, imports and helpers from earlier calls are not defined \
             here, and nothing defined here persists. Stop that job with stop_watcher (watch_id \
             {busy_job}) or wait for it with await_watchers to use the shared namespace again.",
            self.runtime
        ));
        Ok(result)
    }

    // Call before spawning a runtime watcher too: task-local call chains do
    // not propagate into a new Tokio task.
    pub(crate) fn ensure_not_reentrant(&self) -> Result<()> {
        ensure!(
            !RUNTIME_HOST_CALL_CHAIN
                .try_with(|chain| chain.contains(&self.worker_id))
                .unwrap_or(false),
            "nested runtime execution cannot re-enter its active worker; use the current namespace"
        );
        Ok(())
    }

    pub(crate) async fn execute_as(
        &self,
        requested_runtime: &'static str,
        code: &str,
        timeout_ms: Option<u64>,
        host: Arc<dyn RuntimeHost>,
        cancellation: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<PersistentRuntimeResult> {
        let cancellation = self.validate_request(requested_runtime, code, cancellation)?;
        let recovered_from_manifest = self.activate_manifest().await?;
        let timeout = Duration::from_millis(
            timeout_ms
                .unwrap_or(DEFAULT_EXECUTION_TIMEOUT_MS)
                .clamp(1, MAX_EXECUTION_TIMEOUT_MS),
        );

        let mut process = tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("persistent runtime was cancelled before execution; this request did not run"),
            process = self.process.lock() => process,
        };
        let active_job = ActiveJob::claim(&self.active_job);
        let (result, worker_failed, cancelled, namespace_lost, restored_checkpoint) = {
            let process_exited = if let Some(process) = process.as_mut() {
                process.child.try_wait()?.is_some()
            } else {
                false
            };
            if process_exited {
                *process = None;
            }
            let dropped_lost = self
                .dropped_namespace_lost
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            let namespace_lost = if process.is_none() {
                let mut metadata = self.metadata.lock().await;
                if let Some(lost) = dropped_lost {
                    metadata.namespace_lost = Some(lost);
                } else if process_exited && metadata.namespace_lost.is_none() {
                    metadata.namespace_lost = Some(format!(
                        "exited on its own between calls (noticed at {})",
                        now_utc()
                    ));
                }
                metadata.namespace_lost.clone()
            } else {
                None
            };
            let checkpoint_state = if namespace_lost.is_some() {
                if let Some(store) = &self.store {
                    store
                        .runtime_checkpoint(self.session_id, None)
                        .await?
                        .map(|checkpoint| checkpoint.state)
                } else {
                    None
                }
            } else {
                None
            };
            // Take ownership of the live worker for the duration of this
            // request. If the future is dropped/aborted mid-execution (for
            // example when `interrupt_agent` aborts the turn task after the
            // brief cooperative drain window), dropping `running_process`
            // synchronously force-kills the worker process group and leaves
            // `*process == None` rather than stranding a busy worker inside
            // `self.process` for the next call to wedge on.
            let mut running_process = match process.take() {
                Some(existing) => existing,
                None => spawn_worker(&self.root, &self.command, self.worker_source, self.runtime)?,
            };
            let mut in_flight =
                InFlightExecution::arm(&self.dropped_namespace_lost, cancellation.clone());

            let request_id = Uuid::new_v4().to_string();
            let mut chain = RUNTIME_HOST_CALL_CHAIN
                .try_with(Clone::clone)
                .unwrap_or_default();
            chain.push(self.worker_id);
            let result = tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err(anyhow::anyhow!("persistent runtime was cancelled; execution may be partial, effects are not rolled back and the live namespace is lost. Reconcile partial effects before resuming; do not rerun the whole batch")),
                result = RUNTIME_HOST_CALL_CHAIN.scope(chain, execute_request(
                    &mut running_process,
                    &request_id,
                    requested_runtime,
                    code,
                    timeout,
                    checkpoint_state.as_ref(),
                    host,
                )) => result,
            };
            let cancelled = cancellation.is_cancelled();
            let worker_failed = result
                .as_ref()
                .err()
                .is_some_and(|error| !error.is::<RuntimeExecutionError>());
            if worker_failed {
                cancellation.cancel();
                running_process.stop().await;
            } else {
                *process = Some(running_process);
                in_flight.disarm();
            }
            {
                let mut metadata = self.metadata.lock().await;
                if let Some(error) = result.as_ref().err().filter(|_| worker_failed) {
                    let cause = if cancelled {
                        "the call was cancelled".to_string()
                    } else {
                        let error = format!("{error:#}");
                        let line = error.lines().next().unwrap_or_default();
                        line.chars().take(200).collect()
                    };
                    metadata.namespace_lost =
                        Some(format!("was stopped at {} ({cause})", now_utc()));
                } else if namespace_lost.is_some() {
                    metadata.namespace_lost = None;
                }
            }
            in_flight.disarm();
            (
                result,
                worker_failed,
                cancelled,
                namespace_lost.filter(|_| !worker_failed),
                checkpoint_state.is_some(),
            )
        };

        let code_hash = format!("sha256:{}", hex::encode(Sha256::digest(code.as_bytes())));
        if let Some(store) = &self.store {
            let execution_error = result.as_ref().err().map(ToString::to_string);
            store
                .record_runtime_execution(
                    self.session_id,
                    self.worker_id,
                    &code_hash,
                    worker_failed,
                    execution_error.as_deref(),
                )
                .await?;
        }
        let execution_count = {
            let mut metadata = self.metadata.lock().await;
            metadata.execution_count = metadata.execution_count.saturating_add(1);
            metadata.execution_count
        };
        // Publish the durable result before a successor can use this worker.
        drop(active_job);
        drop(process);
        // Without this, the first sign of a restarted worker is a NameError for
        // every name the model defined earlier.
        let note = namespace_lost.map(|lost| {
            format!(
                "Namespace reset: the previous {} worker {lost}, so this call ran in a fresh one. \
                 Variables, imports and helpers from earlier calls are gone; re-define what you need.{}",
                self.runtime,
                if restored_checkpoint {
                    " Names saved by the latest borg.checkpoint were restored."
                } else {
                    ""
                }
            )
        });
        let mut result = match result {
            Ok(result) => PersistentRuntimeResult {
                namespace_reset: note.is_some(),
                note,
                ..result
            },
            Err(error) if worker_failed && !cancelled => bail!(
                "{error:#}. The {} worker was stopped: variables, imports and helpers from \
                 earlier calls are gone, and the next call starts a fresh one",
                self.runtime
            ),
            Err(error) => {
                let Some(note) = note else {
                    return Err(error);
                };
                return Err(match error.downcast::<RuntimeExecutionError>() {
                    Ok(RuntimeExecutionError(error)) => {
                        RuntimeExecutionError(format!("{note}\n\n{error}")).into()
                    }
                    Err(error) => error,
                });
            }
        };
        result.recovered_from_manifest = recovered_from_manifest;
        result.execution_count = execution_count;
        Ok(result)
    }

    pub(crate) async fn stop(&self) {
        let mut process = self.process.lock().await;
        if let Some(mut process) = process.take() {
            process.stop().await;
        }
        drop(process);
        if let Some(store) = &self.store {
            let _ = store
                .stop_runtime_manifest(self.session_id, self.worker_id)
                .await;
        }
    }
}

fn now_utc() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn python_command() -> String {
    std::env::var("BORG_PYTHON_RUNTIME").unwrap_or_else(|_| {
        if cfg!(windows) {
            "python".to_string()
        } else {
            "python3".to_string()
        }
    })
}

fn bun_command() -> String {
    std::env::var("BORG_BUN_RUNTIME").unwrap_or_else(|_| "bun".to_string())
}

fn spawn_worker(root: &Path, command: &str, source: &str, runtime: &str) -> Result<PythonProcess> {
    // Resolve to an absolute path against the supervisor's PATH: the child is
    // about to be given a sanitized PATH that cannot see user install
    // directories such as `~/.bun/bin` or `/opt/homebrew/bin`.
    let program = crate::process_environment::resolve_runtime_program(command);
    let mut process = Command::new(&program);
    // Model-authored code may use the worker namespace and the explicit Borg
    // host-call protocol, but it must not inherit deployment, provider, or
    // control-plane credentials from the supervising process.
    crate::process_environment::configure_runtime_environment(&mut process);
    if matches!(runtime, "javascript" | "typescript") {
        process.arg("--eval").arg(source);
    } else {
        process.arg("-u").arg("-c").arg(source);
    }
    #[cfg(unix)]
    // A process group alone still shares the TUI's controlling terminal: Git
    // and other descendants can print prompts over it, then stop on SIGTTIN.
    // SAFETY: setsid is async-signal-safe and runs only in the child.
    unsafe {
        process.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(windows)]
    process.creation_flags(0x0000_0200);
    let mut child = process
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to start persistent runtime `{command}`"))?;
    let stdin = child
        .stdin
        .take()
        .context("persistent runtime stdin was not piped")?;
    let stdout = child
        .stdout
        .take()
        .context("persistent runtime stdout was not piped")?;
    Ok(PythonProcess {
        group_pid: child.id(),
        child,
        stdin,
        stdout: BufReader::new(stdout),
    })
}

async fn execute_request(
    process: &mut PythonProcess,
    request_id: &str,
    runtime: &'static str,
    code: &str,
    timeout: Duration,
    bootstrap: Option<&Value>,
    host: Arc<dyn RuntimeHost>,
) -> Result<PersistentRuntimeResult> {
    let mut write_buf = Vec::with_capacity(512);
    write_json_line(
        &mut process.stdin,
        &mut write_buf,
        &json!({
            "type": "execute",
            "id": request_id,
            "runtime": runtime,
            "code": code,
            "bootstrap": bootstrap,
        }),
    )
    .await?;

    let deadline = Instant::now() + timeout;
    let timeout_sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
    tokio::pin!(timeout_sleep);

    let mut line_buf = Vec::with_capacity(1024);
    type InFlightHostCall = Pin<Box<dyn Future<Output = (String, Result<Value>)> + Send>>;
    let mut in_flight: FuturesUnordered<InFlightHostCall> = FuturesUnordered::new();
    let mut stdout = crate::secret_scrub::JournalOutputRedactor::default();
    let mut stderr = crate::secret_scrub::JournalOutputRedactor::default();
    let mut pending_output = String::new();
    let mut live_bytes = 0;
    const LIVE_LIMIT: usize = 128 * 1024;
    let period = Duration::from_millis(200);
    let mut output_tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    output_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        enum LoopEvent {
            Timeout,
            Line(std::io::Result<usize>),
            HostDone(String, Result<Value>),
            OutputReady,
        }

        let event = tokio::select! {
            biased;
            _ = &mut timeout_sleep => LoopEvent::Timeout,
            _ = output_tick.tick(), if !pending_output.is_empty() => LoopEvent::OutputReady,
            Some((call_id, outcome)) = in_flight.next(), if !in_flight.is_empty() => {
                LoopEvent::HostDone(call_id, outcome)
            }
            read = process.stdout.read_until(b'\n', &mut line_buf),
                if in_flight.len() < MAX_CONCURRENT_HOST_CALLS =>
            {
                LoopEvent::Line(read)
            }
        };

        match event {
            LoopEvent::OutputReady => host.output(std::mem::take(&mut pending_output)).await,
            LoopEvent::Timeout => bail!("runtime_exec timed out after {} ms", timeout.as_millis()),
            LoopEvent::HostDone(call_id, outcome) => {
                let host_message = match outcome {
                    Ok(result) => json!({
                        "type": "host_result",
                        "id": call_id,
                        "ok": true,
                        "result": result,
                    }),
                    Err(error) => json!({
                        "type": "host_result",
                        "id": call_id,
                        "ok": false,
                        "error": format!("{error:#}"),
                    }),
                };
                write_json_line(&mut process.stdin, &mut write_buf, &host_message).await?;
            }
            LoopEvent::Line(read) => {
                let bytes = read?;
                ensure!(
                    bytes > 0,
                    "persistent {runtime} runtime exited unexpectedly"
                );
                ensure!(
                    line_buf.len() <= MAX_RUNTIME_LINE_BYTES,
                    "persistent runtime message exceeds {MAX_RUNTIME_LINE_BYTES} bytes"
                );
                while matches!(line_buf.last(), Some(b'\n' | b'\r')) {
                    line_buf.pop();
                }
                let mut message: Value = serde_json::from_slice(&line_buf)
                    .with_context(|| "persistent runtime returned invalid protocol JSON")?;
                line_buf.clear();
                let Some(object) = message.as_object_mut() else {
                    bail!("persistent Python runtime message has no type");
                };
                match object.get("type").and_then(Value::as_str) {
                    Some("host_call") => {
                        let call_id = match object.remove("id") {
                            Some(Value::String(id)) => id,
                            _ => bail!("persistent runtime host call has no id"),
                        };
                        let operation = match object.remove("operation") {
                            Some(Value::String(operation)) => operation,
                            _ => bail!("persistent runtime host call has no operation"),
                        };
                        let arguments = object.remove("arguments").unwrap_or(Value::Null);
                        // Polled directly inside `execute_request`'s task so
                        // `RUNTIME_HOST_CALL_CHAIN` task-local ancestry is
                        // inherited by every concurrent call.
                        let host_clone = Arc::clone(&host);
                        in_flight.push(Box::pin(RUNTIME_EXECUTION_DEADLINE.scope(
                            deadline,
                            async move {
                                let outcome = host_clone.call(&operation, arguments).await;
                                (call_id, outcome)
                            },
                        )));
                    }
                    Some("output") => {
                        if live_bytes >= LIVE_LIMIT {
                            continue;
                        }
                        let stream = match object.get("stream").and_then(Value::as_str) {
                            Some("stdout") => &mut stdout,
                            Some("stderr") => &mut stderr,
                            _ => bail!("persistent runtime returned an unknown output stream"),
                        };
                        let chunk = object
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let text = stream.push(chunk);
                        live_bytes += text.len();
                        if live_bytes <= LIVE_LIMIT {
                            pending_output.push_str(&text);
                        }
                        if live_bytes >= LIVE_LIMIT
                            || object.get("limited") == Some(&Value::Bool(true))
                        {
                            live_bytes = LIVE_LIMIT;
                            pending_output
                                .push_str("\n[Live output limit reached; see the final result.]\n");
                        }
                    }
                    Some("result") => {
                        ensure!(
                            object.get("id").and_then(Value::as_str) == Some(request_id),
                            "persistent runtime response id did not match request"
                        );
                        let ok = object
                            .get("ok")
                            .and_then(Value::as_bool)
                            .context("persistent runtime response has no execution status")?;
                        if !ok {
                            let per_field = MAX_RUNTIME_RESULT_BYTES / 4;
                            let mut error = bounded_head_tail(
                                match object.remove("error") {
                                    Some(Value::String(error)) => error,
                                    _ => "persistent runtime execution failed".to_string(),
                                },
                                per_field,
                            );
                            // Execution is not a transaction: preserve evidence of
                            // output/host calls that happened before the exception.
                            for field in ["stdout", "stderr"] {
                                if let Some(Value::String(output)) = object.remove(field)
                                    && !output.is_empty()
                                {
                                    error.push_str(&format!(
                                        "\n\nCaptured {field} before failure:\n{}",
                                        bounded_head_tail(output, per_field),
                                    ));
                                }
                            }
                            return Err(RuntimeExecutionError(error).into());
                        }
                        let result = PersistentRuntimeResult {
                            runtime,
                            persistent: true,
                            recovered_from_manifest: false,
                            execution_count: 0,
                            namespace_reset: false,
                            value: object.remove("value").unwrap_or(Value::Null),
                            stdout: match object.remove("stdout") {
                                Some(Value::String(stdout)) => stdout,
                                _ => String::new(),
                            },
                            stderr: match object.remove("stderr") {
                                Some(Value::String(stderr)) => stderr,
                                _ => String::new(),
                            },
                            note: None,
                        };
                        return Ok(bound_runtime_result(result));
                    }
                    Some(other) => {
                        bail!("persistent runtime returned unknown message type `{other}`")
                    }
                    None => bail!("persistent Python runtime message has no type"),
                }
            }
        }
    }
}

async fn write_json_line(writer: &mut ChildStdin, buf: &mut Vec<u8>, value: &Value) -> Result<()> {
    buf.clear();
    serde_json::to_writer(&mut *buf, value)?;
    buf.push(b'\n');
    let limit = if value["type"] == "host_result" {
        MAX_RUNTIME_LINE_BYTES
    } else {
        MAX_RUNTIME_REQUEST_BYTES
    };
    ensure!(
        buf.len() <= limit,
        "persistent runtime request exceeds {limit} bytes"
    );
    writer.write_all(buf).await?;
    writer.flush().await?;
    Ok(())
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_json_len<T: Serialize>(value: &T) -> usize {
    let mut counter = ByteCounter(0);
    if serde_json::to_writer(&mut counter, value).is_ok() {
        counter.0
    } else {
        usize::MAX
    }
}

/// Keep an oversized result useful instead of failing the whole execution:
/// the model asked for the value, and a head+tail excerpt with a marker lets
/// it decide what to re-query, while the marker is honest about the gap.
fn bound_runtime_result(mut result: PersistentRuntimeResult) -> PersistentRuntimeResult {
    let (_, attachments) =
        crate::native_harness::split_tool_result_attachments_value(&mut result.value);
    if serialized_json_len(&result) > MAX_RUNTIME_RESULT_BYTES {
        let per_field = MAX_RUNTIME_RESULT_BYTES / 4;
        result.stdout = bounded_head_tail(result.stdout, per_field);
        result.stderr = bounded_head_tail(result.stderr, per_field);
        if serialized_json_len(&result) > MAX_RUNTIME_RESULT_BYTES {
            let rendered = serde_json::to_string(&result.value).unwrap_or_default();
            result.value = json!({
                "truncated": true,
                "original_bytes": rendered.len(),
                "preview": bounded_head_tail(rendered, per_field),
            });
        }
    }
    if !attachments.is_empty() {
        result.value[crate::native_harness::TOOL_RESULT_ATTACHMENTS_KEY] = json!(attachments);
    }
    result
}

/// Truncate to `max_bytes`, keeping the head and the tail (the end of a long
/// output is usually the interesting part) with a marker for the gap.
pub(crate) fn bounded_head_tail(text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let tail_len = max_bytes / 4;
    let head_len = max_bytes.saturating_sub(tail_len);
    let mut head_end = head_len.min(text.len());
    while !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len().saturating_sub(tail_len).max(head_end);
    while !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!(
        "{}\n\n[… {} bytes truncated of {} …]\n\n{}",
        &text[..head_end],
        tail_start - head_end,
        text.len(),
        &text[tail_start..]
    )
}

// This worker intentionally has no third-party dependency and defers heavy
// stdlib imports (`asyncio`, `traceback`) until first use to keep cold start
// near bare CPython (~20 ms). It preserves a normal Python namespace across
// requests, multiplexes concurrent host calls across threads, `borg.batch`,
// and `borg.aio` (`asyncio.gather`) over the host JSON-lines transport, and
// reuses a single asyncio event loop across top-level awaits.
const PYTHON_WORKER_SOURCE: &str = r#"
import ast
import io
import json
import os
import sys
import threading

# User code and its children must not read or corrupt the host's JSON control
# streams. Duplicate both fds as non-inheritable and point fds 0 and 1 at devnull.
_IN_FD = os.dup(0)
os.set_inheritable(_IN_FD, False)
_OUT_FD = os.dup(1)
os.set_inheritable(_OUT_FD, False)
with open(os.devnull, "rb") as _user_stdin:
    os.dup2(_user_stdin.fileno(), 0)
with open(os.devnull, "wb") as _user_stdout:
    os.dup2(_user_stdout.fileno(), 1)

_WRITE_LOCK = threading.Lock()
_RECV_COND = threading.Condition()
_READER_ACTIVE = False
_WAITERS = 0
_IN_BUF = bytearray()
_PENDING = {}
_ASYNC_WAITERS = {}
_NEXT_CALL_ID = 0
_ASYNCIO = None
_EVENT_LOOP = None
_ASYNC_READER_INSTALLED = False

_COMPACT_ENCODER = json.JSONEncoder(separators=(",", ":"), default=repr)
_COMPACT_STRICT = json.JSONEncoder(separators=(",", ":"))

async def _coro_probe():
    return None
_probe_obj = _coro_probe()
_CORO_TYPE = type(_probe_obj)
_probe_obj.close()
del _coro_probe, _probe_obj

NAMESPACE = {"__name__": "__borg_runtime__"}


def _write_raw(data):
    n = os.write(_OUT_FD, data)
    if n == len(data):
        return
    if n <= 0:
        raise RuntimeError("Borg host closed the runtime")
    view = memoryview(data)
    total = len(view)
    sent = n
    while sent < total:
        n = os.write(_OUT_FD, view[sent:])
        if n <= 0:
            raise RuntimeError("Borg host closed the runtime")
        sent += n


def _encode_response(payload):
    try:
        return (_COMPACT_ENCODER.encode(payload) + "\n").encode("utf-8")
    except TypeError:
        safe = dict(payload)
        if "value" in safe:
            safe["value"] = repr(safe["value"])
        return (_COMPACT_ENCODER.encode(safe) + "\n").encode("utf-8")


def _json_safe(value):
    try:
        _COMPACT_STRICT.encode(value)
        return value
    except Exception:
        return repr(value)


_EXCEPTION_GROUP = getattr(__builtins__, "BaseExceptionGroup", ())


def _user_traceback(tb):
    # Keep the user's frames: from the first one in NAMESPACE (when present;
    # before it run this worker and asyncio), minus this worker's own frames
    # (`_run_code`, the borg client's call/wait plumbing).
    import types
    entries = []
    while tb is not None:
        entries.append(tb)
        tb = tb.tb_next
    start = next((i for i, entry in enumerate(entries) if entry.tb_frame.f_globals is NAMESPACE), 0)
    head = None
    for entry in reversed(entries[start:]):
        if entry.tb_frame.f_globals is not globals():
            head = types.TracebackType(head, entry.tb_frame, entry.tb_lasti, entry.tb_lineno)
    return head


def _format_exception(error):
    import traceback
    pending, seen = [error], set()
    while pending:
        current = pending.pop()
        if current is None or id(current) in seen:
            continue
        seen.add(id(current))
        current.__traceback__ = (None if isinstance(current, BorgError)
                                 else _user_traceback(current.__traceback__))
        pending += [current.__cause__, current.__context__]
        if isinstance(current, _EXCEPTION_GROUP):
            pending += current.exceptions
    return "".join(traceback.format_exception(error))


def _pop_buffered_line():
    nl = _IN_BUF.find(b"\n")
    if nl < 0:
        return None
    line = bytes(_IN_BUF[:nl])
    del _IN_BUF[:nl + 1]
    return line


def _read_line_sync():
    while True:
        line = _pop_buffered_line()
        if line is not None:
            return line
        try:
            chunk = os.read(_IN_FD, 65536)
        except BlockingIOError:
            import select
            select.select([_IN_FD], [], [])
            continue
        if not chunk:
            return None
        _IN_BUF.extend(chunk)


def _deliver_host_result(msg):
    rid = msg.get("id")
    res = (True, msg.get("result")) if msg.get("ok") else (False, msg.get("error", "Borg host call failed"))
    if rid in _PENDING:
        _PENDING[rid] = res
    waiter = _ASYNC_WAITERS.pop(rid, None)
    if waiter is not None:
        loop, fut = waiter
        def _resolve(f=fut, r=res):
            if not f.done():
                if r[0]:
                    f.set_result(r[1])
                else:
                    f.set_exception(BorgError(r[1]))
        loop.call_soon_threadsafe(_resolve)


def _install_async_reader(loop):
    global _ASYNC_READER_INSTALLED
    if _ASYNC_READER_INSTALLED or os.name != "posix":
        return
    os.set_blocking(_IN_FD, False)
    def _on_readable():
        global _ASYNC_READER_INSTALLED
        while True:
            try:
                chunk = os.read(_IN_FD, 65536)
            except BlockingIOError:
                break
            if not chunk:
                with _RECV_COND:
                    for rid, (_, fut) in list(_ASYNC_WAITERS.items()):
                        if not fut.done():
                            fut.set_exception(RuntimeError("Borg host closed the runtime"))
                    _ASYNC_WAITERS.clear()
                _uninstall_async_reader(loop)
                return
            _IN_BUF.extend(chunk)
        while True:
            line = _pop_buffered_line()
            if line is None:
                break
            msg = json.loads(line)
            if msg.get("type") == "host_result":
                with _RECV_COND:
                    _deliver_host_result(msg)
                    _RECV_COND.notify_all()
        if not _ASYNC_WAITERS:
            _uninstall_async_reader(loop)
    loop.add_reader(_IN_FD, _on_readable)
    _ASYNC_READER_INSTALLED = True
    if _IN_BUF:
        loop.call_soon(_on_readable)


def _uninstall_async_reader(loop):
    global _ASYNC_READER_INSTALLED
    if not _ASYNC_READER_INSTALLED:
        return
    try:
        loop.remove_reader(_IN_FD)
    except Exception:
        pass
    try:
        os.set_blocking(_IN_FD, True)
    except Exception:
        pass
    _ASYNC_READER_INSTALLED = False


def _run_async(coro):
    global _ASYNCIO, _EVENT_LOOP
    if _ASYNCIO is None:
        import asyncio
        _ASYNCIO = asyncio
    if _EVENT_LOOP is None or _EVENT_LOOP.is_closed():
        _EVENT_LOOP = _ASYNCIO.new_event_loop()
    _ASYNCIO.set_event_loop(_EVENT_LOOP)
    try:
        return _EVENT_LOOP.run_until_complete(coro)
    finally:
        _uninstall_async_reader(_EVENT_LOOP)
        _ASYNC_WAITERS.clear()


def _next_id():
    global _NEXT_CALL_ID
    _NEXT_CALL_ID += 1
    return str(_NEXT_CALL_ID)


def _send_and_wait_sync(operation, arguments):
    with _RECV_COND:
        call_id = _next_id()
        _PENDING[call_id] = None
    frame = (_COMPACT_STRICT.encode({
        "type": "host_call",
        "id": call_id,
        "operation": operation,
        "arguments": {} if arguments is None else arguments,
    }) + "\n").encode("utf-8")
    try:
        with _WRITE_LOCK:
            _write_raw(frame)
    except BaseException:
        with _RECV_COND:
            _PENDING.pop(call_id, None)
        raise
    return _wait_pending(call_id)


def _wait_pending(call_id):
    global _READER_ACTIVE, _WAITERS
    with _RECV_COND:
        while True:
            entry = _PENDING.get(call_id)
            if entry is not None:
                del _PENDING[call_id]
                ok, payload = entry
                if ok:
                    return payload
                raise BorgError(payload)
            if _READER_ACTIVE:
                _WAITERS += 1
                try:
                    _RECV_COND.wait()
                finally:
                    _WAITERS -= 1
                continue
            _READER_ACTIVE = True
            _RECV_COND.release()
            try:
                line = _read_line_sync()
            finally:
                _RECV_COND.acquire()
                _READER_ACTIVE = False
            if line is None:
                for pending_id, val in list(_PENDING.items()):
                    if val is None:
                        _PENDING[pending_id] = (False, "Borg host closed the runtime")
                if _WAITERS:
                    _RECV_COND.notify_all()
                raise RuntimeError("Borg host closed the runtime")
            msg = json.loads(line)
            if msg.get("type") == "host_result":
                _deliver_host_result(msg)
            if _WAITERS:
                _RECV_COND.notify_all()


def _restore_namespace(state):
    if not isinstance(state, dict):
        raise RuntimeError("runtime checkpoint namespace state must be an object")
    for name, value in state.items():
        # Checkpoints are data, not executable code. Only ordinary public
        # Python identifiers become namespace bindings; internal/runtime names
        # cannot be shadowed by persisted state.
        if isinstance(name, str) and name.isidentifier() and not name.startswith("_"):
            NAMESPACE[name] = value


class BorgError(RuntimeError):
    """A Borg capability refused or failed the call."""


def _tool_arguments(arguments=None, fields=None):
    if arguments is not None and not isinstance(arguments, dict):
        raise TypeError("Borg tool arguments must be an object")
    merged = {**({} if arguments is None else arguments), **(fields or {})}
    if "async_" in merged:
        if "async" in merged:
            raise TypeError("use either async_ or async, not both")
        merged["async"] = merged.pop("async_")
    return merged


class _AsyncBorg:
    """Async mirror of `borg` for concurrent calls via `await asyncio.gather(...)`."""

    def __init__(self, sync_borg):
        self._sync = sync_borg

    def call(self, operation, arguments=None, /, **fields):
        global _ASYNCIO
        arguments = _tool_arguments(arguments, fields)
        if _ASYNCIO is None:
            import asyncio
            _ASYNCIO = asyncio
        loop = _ASYNCIO.get_running_loop()
        if os.name != "posix":
            return loop.run_in_executor(None, self._sync.call, operation, arguments)
        fut = loop.create_future()
        with _RECV_COND:
            call_id = _next_id()
            _ASYNC_WAITERS[call_id] = (loop, fut)
        frame = (_COMPACT_STRICT.encode({
            "type": "host_call",
            "id": call_id,
            "operation": operation,
            "arguments": arguments,
        }) + "\n").encode("utf-8")
        try:
            with _WRITE_LOCK:
                _write_raw(frame)
        except BaseException:
            _ASYNC_WAITERS.pop(call_id, None)
            raise
        _install_async_reader(loop)
        return fut

    def tool(self, name, arguments=None, /, **fields):
        return self.call("borg_tool", {"name": name, "arguments": _tool_arguments(arguments, fields)})

    def exec(self, command=None, **kwargs):
        arguments = {"cmd": command} if isinstance(command, str) else command
        return self.tool("exec", _tool_arguments(arguments, kwargs))

    sh = exec

    def list(self, path=".", limit=200):
        return self.call("list_files", {"path": path, "limit": limit})

    ls = list

    def read(self, path, **kwargs):
        arguments = {"path": path}
        arguments.update(kwargs)
        return self.call("read_file", arguments)

    def search(self, pattern, **kwargs):
        arguments = {"pattern": pattern}
        arguments.update(kwargs)
        return self.call("search_files", arguments)

    def write(self, path, content, overwrite=True, **kwargs):
        arguments = {"path": path, "content": content, "overwrite": overwrite}
        arguments.update(kwargs)
        return self.call("write_file", arguments)

    def edit(self, path, old_text, new_text, **kwargs):
        arguments = {"path": path, "old_text": old_text, "new_text": new_text}
        arguments.update(kwargs)
        return self.call("edit_file", arguments)

    def image(self, *paths):
        flat = []
        for item in paths:
            if isinstance(item, (list, tuple)):
                flat.extend(str(p) for p in item)
            else:
                flat.append(str(item))
        return self.call("inspect_image", {"paths": flat})

    def tools(self, query=None, limit=10):
        return self.call("capabilities", {} if query is None else {"query": query, "limit": limit})

    def mcp(self, name, arguments=None):
        return self.call("mcp_call", {"name": name, "arguments": {} if arguments is None else arguments})

    def __getattr__(self, name):
        if name.startswith("__"):
            raise AttributeError(name)
        return lambda arguments=None, /, **fields: self.tool(name, _tool_arguments(arguments, fields))


class Borg:
    BorgError = BorgError

    def __init__(self):
        self.rlm = Rlm(self)
        self.harness = Harness(self)
        self.aio = _AsyncBorg(self)

    def call(self, operation, arguments=None, /, **fields):
        arguments = _tool_arguments(arguments, fields)
        return _send_and_wait_sync(operation, arguments)

    def batch(self, calls, *, return_exceptions=False, max_concurrency=32):
        """Run multiple `(name, arguments)` host calls concurrently in pipelined waves."""
        _ALIASES = {
            "read": "read_file",
            "write": "write_file",
            "edit": "edit_file",
            "search": "search_files",
            "list": "list_files",
            "ls": "list_files",
            "sh": "exec",
        }
        normalized = []
        for item in calls:
            if isinstance(item, dict):
                op = item.get("operation") or item.get("name")
                args = item.get("arguments")
            elif isinstance(item, (tuple, list)) and 1 <= len(item) <= 2:
                op = item[0]
                args = item[1] if len(item) == 2 else {}
            else:
                raise TypeError("each batch entry must be (name, arguments_dict), (name,), or {'name': ..., 'arguments': ...}")
            if not isinstance(op, str) or not op:
                raise TypeError("batch call name must be a non-empty string")
            op = _ALIASES.get(op, op)
            if op == "exec" and isinstance(args, str):
                args = {"cmd": args}
            normalized.append((op, _tool_arguments(args)))
        if not normalized:
            return []
        chunk_size = max(1, min(int(max_concurrency), 64))
        results = []
        for start in range(0, len(normalized), chunk_size):
            chunk = normalized[start:start + chunk_size]
            call_ids = []
            frames = []
            with _RECV_COND:
                for op, args in chunk:
                    cid = _next_id()
                    _PENDING[cid] = None
                    call_ids.append(cid)
                    frames.append((_COMPACT_STRICT.encode({
                        "type": "host_call",
                        "id": cid,
                        "operation": op,
                        "arguments": args,
                    }) + "\n").encode("utf-8"))
            try:
                with _WRITE_LOCK:
                    _write_raw(b"".join(frames))
            except BaseException:
                with _RECV_COND:
                    for cid in call_ids:
                        _PENDING.pop(cid, None)
                raise
            first_error = None
            for cid in call_ids:
                try:
                    results.append(_wait_pending(cid))
                except BorgError as error:
                    if return_exceptions:
                        results.append(error)
                    elif first_error is None:
                        first_error = error
            if first_error is not None:
                raise first_error
        return results

    def exec(self, command=None, **kwargs):
        # Preserve the string shorthand, while accepting the exact exec schema
        # (including session_id for stdin/polling) like every catalog method.
        arguments = {"cmd": command} if isinstance(command, str) else command
        return self.tool("exec", _tool_arguments(arguments, kwargs))

    sh = exec

    def list(self, path=".", limit=200):
        return self.call("list_files", {"path": path, "limit": limit})

    ls = list

    def read(self, path, **kwargs):
        arguments = {"path": path}
        arguments.update(kwargs)
        return self.call("read_file", arguments)

    def search(self, pattern, **kwargs):
        arguments = {"pattern": pattern}
        arguments.update(kwargs)
        return self.call("search_files", arguments)

    def history(self, text=None, **kwargs):
        arguments = {}
        if text is not None:
            arguments["text"] = text
        arguments.update(kwargs)
        return self.call("history", arguments)

    def history_index(self, after_sequence=None, limit=None, **fields):
        arguments = after_sequence if isinstance(after_sequence, dict) else {
            **({} if after_sequence is None else {"after_sequence": after_sequence}),
            **({} if limit is None else {"limit": limit}),
        }
        return self.tool("history_index", _tool_arguments(arguments, fields))

    def semantic_search(self, query, **kwargs):
        """Run read-only BorgSearch retrieval through the scoped Web MCP bridge.

        Hits are candidates and must be resolved through the returned source
        contract before they are treated as evidence.
        """
        arguments = {"query": query}
        arguments.update(kwargs)
        return self.call("mcp_call", {
            "name": "mcp__borg__search_documents",
            "arguments": arguments,
        })

    def retrieval_adapter(self, adapter_id, query=None):
        spec = self.call("retrieval_adapter", {"id": adapter_id})
        language = spec.get("manifest", {}).get("language")
        if language != "python":
            raise RuntimeError(
                f"retrieval adapter {adapter_id!r} uses {language!r}; execute it from a matching runtime"
            )
        namespace = {"borg": self, "__name__": f"__borg_retriever_{adapter_id}__"}
        exec(compile(spec["source"], f"<retrieval-adapter:{adapter_id}>", "exec"), namespace, namespace)
        retrieve = namespace.get("retrieve")
        if not callable(retrieve):
            raise RuntimeError(f"retrieval adapter {adapter_id!r} has no retrieve(query) entrypoint")
        value = retrieve(query)
        if isinstance(value, _CORO_TYPE):
            value = _run_async(value)
        return _json_safe(value)

    def test_retrieval_adapter(self, adapter_id):
        spec = self.call("retrieval_adapter", {"id": adapter_id})
        tests = spec.get("tests")
        if not tests:
            return {"id": adapter_id, "tested": False, "reason": "no tests.source"}
        namespace = {"borg": self, "__name__": f"__borg_retriever_test_{adapter_id}__"}
        exec(compile(spec["source"], f"<retrieval-adapter:{adapter_id}>", "exec"), namespace, namespace)
        exec(compile(tests, f"<retrieval-adapter-tests:{adapter_id}>", "exec"), namespace, namespace)
        retrieve = namespace.get("retrieve")
        test = namespace.get("test")
        if not callable(retrieve) or not callable(test):
            raise RuntimeError(f"retrieval adapter {adapter_id!r} must define retrieve and test")
        value = test(retrieve, self)
        if isinstance(value, _CORO_TYPE):
            value = _run_async(value)
        return {"id": adapter_id, "tested": True, "passed": True, "result": _json_safe(value)}

    def runtime_status(self):
        return self.call("runtime_status", {})

    def checkpoint(self, key, state):
        return self.call("runtime_checkpoint", {"key": key, "state": state})

    def restore(self, key=None):
        arguments = {} if key is None else {"key": key}
        return self.call("runtime_restore", arguments)

    def write(self, path, content, overwrite=True, **kwargs):
        arguments = {"path": path, "content": content, "overwrite": overwrite}
        arguments.update(kwargs)
        return self.call("write_file", arguments)

    def edit(self, path, old_text, new_text, **kwargs):
        arguments = {"path": path, "old_text": old_text, "new_text": new_text}
        arguments.update(kwargs)
        return self.call("edit_file", arguments)

    def image(self, *paths):
        flat = []
        for item in paths:
            if isinstance(item, (list, tuple)):
                flat.extend(str(p) for p in item)
            else:
                flat.append(str(item))
        return self.call("inspect_image", {"paths": flat})

    def tool(self, name, arguments=None, /, **fields):
        return self.call("borg_tool", {"name": name, "arguments": _tool_arguments(arguments, fields)})

    def tools(self, query=None, limit=10):
        """All available catalog/native tools, or ranked matches with schemas."""
        return self.call("capabilities", {} if query is None else {"query": query, "limit": limit})

    def __getattr__(self, name):
        # Any other attribute is a Borg capability. The bootstrap above installs `borg` in the namespace; it is not an importable module.
        if name.startswith("__"):
            raise AttributeError(name)
        return lambda arguments=None, /, **fields: self.tool(name, _tool_arguments(arguments, fields))

    def mcp_tools(self):
        return self.call("mcp_tools", {})

    def mcp(self, name, arguments=None):
        return self.call("mcp_call", {"name": name, "arguments": {} if arguments is None else arguments})

    def environment(self, extension_id, server=None):
        return ExtensionEnvironment(self, extension_id, server)

    def storage(self, extension_id):
        return PluginStorage(self, extension_id)


class Harness:
    def __init__(self, borg):
        self.borg = borg

    def __call__(self, arguments=None, /, **fields):
        return self.borg.tool("harness", _tool_arguments(arguments, fields))

    def _call(self, op, **arguments):
        return self({"op": op, **arguments})

    def list(self, kind=None, scope=None, limit=128):
        arguments = {"limit": limit}
        if kind is not None:
            arguments["kind"] = kind
        if scope is not None:
            arguments["scope"] = scope
        return self._call("list", **arguments).get("entries", [])

    def overview(self, limit=8):
        return self._call("overview", limit=limit)

    def get(self, kind, entry_id, scope="local"):
        return self._call("get", kind=kind, id=entry_id, scope=scope).get("entry")

    def create(self, kind, title, content, scope="local", **options):
        return self._call("create", kind=kind, title=title, content=content, scope=scope, **options)["entry"]

    def update(self, kind, entry_id, title=None, content=None, scope="local", **options):
        arguments = {"kind": kind, "id": entry_id, "scope": scope, **options}
        if title is not None:
            arguments["title"] = title
        if content is not None:
            arguments["content"] = content
        return self._call("update", **arguments)["entry"]

    def delete(self, entry_id, kind=None, scope="local"):
        arguments = {"id": entry_id, "scope": scope}
        if kind is not None:
            arguments["kind"] = kind
        return self._call("delete", **arguments)

    def refine(self, trigger, changes=None, evidence="", outcome="", scope="local"):
        if isinstance(changes, str):
            changes = [changes]
        return self._call(
            "refine",
            trigger=trigger,
            changes=[] if changes is None else list(changes),
            evidence=evidence,
            outcome=outcome,
            scope=scope,
        )["refinement"]

    def plan_refinement(self, observation):
        return self._call("plan_refinement", content=observation).get("steps", [])

    def rollback(self, steps=1):
        return self._call("rollback", steps=steps)["state"]


class ExtensionEnvironment:
    def __init__(self, borg, extension_id, server=None):
        self.borg = borg
        self.extension_id = str(extension_id)
        self.server = None if server is None else str(server)

    def _prefix(self):
        extension = "".join(character if character.isalnum() or character == "_" else "_" for character in self.extension_id)
        prefix = f"mcp__{extension}__"
        if self.server:
            server = "".join(character if character.isalnum() or character == "_" else "_" for character in self.server)
            prefix += f"{server}__"
        return prefix

    @staticmethod
    def _normalize_tool_name(value):
        return "".join(
            character if ("A" <= character <= "Z" or "a" <= character <= "z" or "0" <= character <= "9" or character in "_-") else "_"
            for character in str(value)
        )

    def tools(self):
        return [tool for tool in self.borg.mcp_tools() if tool.get("name", "").startswith(self._prefix())]

    def call(self, tool, arguments=None):
        name = str(tool)
        if not name.startswith("mcp__"):
            normalized = self._normalize_tool_name(name)
            matches = [
                candidate["name"]
                for candidate in self.tools()
                if candidate["name"].endswith(f"__{name}")
                or candidate["name"].endswith(f"__{normalized}")
            ]
            if len(matches) != 1:
                raise RuntimeError(f"environment tool {name!r} resolved to {len(matches)} tools")
            name = matches[0]
        else:
            name = self._normalize_tool_name(name)
            if not name.startswith(self._prefix()):
                raise RuntimeError(f"tool {tool!r} is outside this environment")
        return self.borg.mcp(name, arguments)

    def __getattr__(self, name):
        return lambda arguments=None: self.call(name, arguments)


class PluginStorage:
    def __init__(self, borg, extension_id):
        self.borg = borg
        self.extension_id = str(extension_id)

    def _call(self, operation, scope="session", **arguments):
        return self.borg.call("plugin_store", {
            "extension_id": self.extension_id,
            "scope": scope,
            "op": operation,
            **arguments,
        })

    def get(self, key, scope="session"):
        return self._call("get", scope, key=key).get("entry")

    def list(self, prefix=None, scope="session", limit=200):
        arguments = {"limit": limit}
        if prefix is not None:
            arguments["prefix"] = prefix
        return self._call("list", scope, **arguments).get("entries", [])

    def commit(self, idempotency_key, writes=None, artifacts=None, provenance=None, scope="session"):
        return self._call(
            "commit",
            scope,
            idempotency_key=idempotency_key,
            writes=[] if writes is None else list(writes),
            artifacts=[] if artifacts is None else list(artifacts),
            provenance={} if provenance is None else provenance,
        )

    def verify_artifact(self, artifact_id, scope="session"):
        return self._call("verify_artifact", scope, artifact_id=artifact_id)


class RlmHandle:
    def __init__(self, borg, snapshot):
        self.borg = borg
        self.snapshot = snapshot
        self.session_id = snapshot.get("session_id")
        self.task_name = snapshot.get("task_name")

    def __await__(self):
        async def ready():
            return self
        return ready().__await__()

    def refresh(self):
        agents = self.borg.rlm.list()
        for agent in agents:
            if agent.get("session_id") == self.session_id:
                self.snapshot = agent
                return self
        return self

    def followup(self, message):
        return self.borg.tool("followup_task", {"target": self.task_name or self.session_id, "message": message})

    def interrupt(self):
        return self.borg.tool("interrupt_agent", {"target": self.task_name or self.session_id})

    def send(self, message):
        return self.borg.tool("send_message", {"target": self.task_name or self.session_id, "message": message})

    def wait(self, timeout_ms=None):
        return self.borg.tool("wait_agent", {} if timeout_ms is None else {"timeout_ms": timeout_ms})


class Rlm:
    def __init__(self, borg):
        self.borg = borg

    def __call__(self, message, task_name=None, **options):
        task_name = task_name or f"runtime-{os.urandom(6).hex()}"
        arguments = {"task_name": task_name, "message": str(message)}
        for key in ("provider", "model", "reasoning_effort"):
            if key in options and options[key] is not None:
                arguments[key] = options[key]
        return RlmHandle(self.borg, self.borg.tool("spawn_agent", arguments))

    def list(self, path_prefix=None):
        arguments = {} if path_prefix is None else {"path_prefix": path_prefix}
        return self.borg.tool("list_agents", arguments).get("agents", [])

    run = __call__
    list_subagents = list


class ComputerUse:
    def __call__(self, op, **arguments):
        return NAMESPACE["borg"].tool("computer_use", {**arguments, "op": op})

    def capabilities(self):
        return self("capabilities")

    def list_windows(self, display=None):
        return self("list_windows", **({"display": display} if display else {}))

    def screenshot(self, scope, window_id=None, display=None):
        return self("screenshot", scope=scope, **({"window_id": window_id} if window_id else {}),
                    **({"display": display} if display else {}))

    def launch(self, argv, **options):
        return self("launch", argv=list(argv), **options)

    def start_display(self, **options):
        return self("start_display", **options)

    def stop_display(self):
        return self("stop_display")

    def attach_display(self, display_id):
        return self("attach_display", display_id=display_id)

    def pointer_move(self, window_id, dx=0, dy=0, **options):
        return self("pointer_move", window_id=window_id, dx=dx, dy=dy, **options)

    def observe(self, window_id, **options):
        return self("observe", window_id=window_id, **options)

    def click(self, window_id, element_id, observation_id, confirmed=False):
        return self("click", window_id=window_id, element_id=element_id, observation_id=observation_id, **({"confirmed": True} if confirmed else {}))

    def set_value(self, window_id, element_id, observation_id, text, confirmed=False):
        return self("set_value", window_id=window_id, element_id=element_id, observation_id=observation_id, text=text, **({"confirmed": True} if confirmed else {}))

    def type_text(self, window_id, text):
        return self("type_text", window_id=window_id, text=text)

    def key(self, window_id, keys, **options):
        return self("key", window_id=window_id, keys=keys, **options)

    def pointer_click(self, window_id, **options):
        return self("pointer_click", window_id=window_id, **options)

    def scroll(self, window_id, dx=0, dy=0, **options):
        return self("scroll", window_id=window_id, dx=dx, dy=dy, **options)

    def drag(self, window_id, from_x, from_y, to_x, to_y, **options):
        return self("drag", window_id=window_id, from_x=from_x, from_y=from_y, to_x=to_x, to_y=to_y, **options)


NAMESPACE["borg"] = Borg()
NAMESPACE["cua"] = ComputerUse()


def _run_code(source, stdout, stderr):
    # Not ast.parse: its frame would show in the SyntaxError traceback.
    tree = compile(source, "<borg-runtime>", "exec", flags=ast.PyCF_ONLY_AST)
    value = None
    prev_out, prev_err = sys.stdout, sys.stderr
    sys.stdout, sys.stderr = stdout, stderr
    try:
        if tree.body and isinstance(tree.body[-1], ast.Expr):
            prefix = ast.Module(body=tree.body[:-1], type_ignores=[])
            if prefix.body:
                prefix_code = compile(
                    prefix,
                    "<borg-runtime>",
                    "exec",
                    flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT,
                )
                prefix_value = eval(prefix_code, NAMESPACE, NAMESPACE)
                if isinstance(prefix_value, _CORO_TYPE):
                    _run_async(prefix_value)
            expression = ast.Expression(tree.body[-1].value)
            compiled = compile(expression, "<borg-runtime>", "eval", flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT)
            value = eval(compiled, NAMESPACE, NAMESPACE)
        else:
            compiled = compile(tree, "<borg-runtime>", "exec", flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT)
            value = eval(compiled, NAMESPACE, NAMESPACE)
        if isinstance(value, _CORO_TYPE):
            value = _run_async(value)
    finally:
        sys.stdout, sys.stderr = prev_out, prev_err
    return value


class _Output(io.StringIO):
    """Mirror complete lines without making stdout part of the control pipe."""

    def __init__(self, stream):
        super().__init__()
        self.stream = stream
        self.remaining = 64 * 1024
        self.limited = False
        self.pending = ""

    def write(self, text):
        written = super().write(text)
        if self.limited:
            return written
        preview = text[:self.remaining]
        self.remaining -= len(preview)
        self.limited = len(preview) < len(text)
        self.pending += preview
        if self.limited or "\n" in preview or len(self.pending) >= 4096:
            with _WRITE_LOCK:
                _write_raw(_encode_response({"type": "output", "stream": self.stream,
                                             "text": self.pending, "limited": self.limited}))
            self.pending = ""
        return written


while True:
    raw_line = _read_line_sync()
    if raw_line is None:
        break
    try:
        message = json.loads(raw_line)
        if message.get("type") != "execute":
            continue
        stdout = _Output("stdout")
        stderr = _Output("stderr")
        try:
            if message.get("bootstrap") is not None:
                _restore_namespace(message["bootstrap"])
            value = _run_code(message.get("code", ""), stdout, stderr)
            response = {
                "type": "result",
                "id": message.get("id"),
                "ok": True,
                "value": value,
                "stdout": stdout.getvalue(),
                "stderr": stderr.getvalue(),
            }
        except BaseException as error:
            response = {
                "type": "result",
                "id": message.get("id"),
                "ok": False,
                "error": _format_exception(error),
                "stdout": stdout.getvalue(),
                "stderr": stderr.getvalue(),
            }
        with _WRITE_LOCK:
            _write_raw(_encode_response(response))
    except BaseException as error:
        with _WRITE_LOCK:
            _write_raw(_encode_response({
                "type": "result",
                "id": None,
                "ok": False,
                "error": _format_exception(error),
            }))
"#;

// Bun is optional. The worker uses one persistent VM context and the same
// JSON-lines host protocol as Python. Synchronous top-level declarations and
// assignments survive requests; code that needs an async block can use an
// explicit `return` from the worker's async wrapper. TypeScript is transpiled
// by a cached Bun.Transpiler when available, while JavaScript is passed through.
const BUN_WORKER_SOURCE: &str = r#"
const readline = require("node:readline");
const vm = require("node:vm");

const protocolOut = process.stdout;
const pending = new Map();
const context = vm.createContext({});
let tsTranspiler = null;
let nextCallId = 0;
let stdout = "";
let stderr = "";

function send(message) {
  protocolOut.write(JSON.stringify(message) + "\n");
}

function sendResult(id, value) {
  const normalized = value === undefined ? null : value;
  try {
    protocolOut.write(JSON.stringify({type: "result", id, ok: true, value: normalized, stdout, stderr}) + "\n");
  } catch (_) {
    protocolOut.write(JSON.stringify({type: "result", id, ok: true, value: String(normalized), stdout, stderr}) + "\n");
  }
}

function jsonSafe(value) {
  if (value === undefined) return null;
  try {
    return JSON.parse(JSON.stringify(value));
  } catch (_) {
    return String(value);
  }
}

function restoreNamespace(state) {
  if (state === null || typeof state !== "object" || Array.isArray(state)) {
    throw new Error("runtime checkpoint namespace state must be an object");
  }
  for (const [name, value] of Object.entries(state)) {
    // Checkpoints are data, not executable code. Do not allow persisted data
    // to shadow runtime internals or create arbitrary global property names.
    if (/^[A-Za-z][A-Za-z0-9]*$/.test(name)) context[name] = value;
  }
}

function format(value) {
  if (typeof value === "string") return value;
  if (typeof value === "number") return String(value);
  try { return JSON.stringify(value); } catch (_) { return String(value); }
}

function recordOutput(stream, values) {
  const text = values.map(format).join(" ") + "\n";
  const length = stream === "stdout" ? stdout.length : stderr.length;
  if (stream === "stdout") stdout += text;
  else stderr += text;
  const limit = 64 * 1024;
  if (length <= limit) {
    const preview = text.slice(0, limit - length);
    send({type: "output", stream, text: preview.replace(/[\uD800-\uDBFF]$/, ""),
          limited: preview.length < text.length});
  }
}

const runtimeConsole = {
  log: (...values) => recordOutput("stdout", values),
  info: (...values) => recordOutput("stdout", values),
  warn: (...values) => recordOutput("stderr", values),
  error: (...values) => recordOutput("stderr", values),
};

class BorgError extends Error {
  constructor(message) { super(message); this.name = "BorgError"; }
}

function toolArguments(arguments_ = {}) {
  if (arguments_ === null) return {};
  if (typeof arguments_ !== "object" || Array.isArray(arguments_)) {
    throw new TypeError("Borg tool arguments must be an object");
  }
  return arguments_;
}

function hostCall(operation, arguments_) {
  const id = String(++nextCallId);
  send({type: "host_call", id, operation, arguments: arguments_ ?? {}});
  return new Promise((resolve, reject) => pending.set(id, {resolve, reject}));
}

// Only the user's frames: drop this worker's own ([eval]) and Bun internals.
function formatError(error) {
  if (error instanceof BorgError) return String(error);
  const stack = error && typeof error.stack === "string" ? error.stack : String(error);
  let lines = stack.split("\n");
  // Bun prefixes the throwing source line; drop it when that line is ours.
  if (/\[eval\]:\d+$/.test(lines[0])) lines = lines.slice(lines.indexOf("") + 1);
  return lines
    .filter(line => !/^\s+at .*(\[eval\]|\((unknown|native)\)|\((node|internal|native):)/.test(line))
    .join("\n");
}

const borg = {
  BorgError,
  call: (name, arguments_ = {}) => hostCall(name, toolArguments(arguments_)),
  exec: (command = {}, options = {}) => borg.tool("exec", {
    ...toolArguments(typeof command === "string" ? {cmd: command} : command), ...toolArguments(options),
  }),
  sh: (command = {}, options = {}) => borg.exec(command, options),
  list: (path = ".", limit = 200) => hostCall("list_files", {path, limit}),
  ls: (path = ".", limit = 200) => hostCall("list_files", {path, limit}),
  read: (path, options = {}) => hostCall("read_file", {path, ...options}),
  search: (pattern, options = {}) => hostCall("search_files", {pattern, ...options}),
  history: (text, options = {}) => hostCall("history", {
    ...(text === undefined || text === null ? {} : {text}), ...options,
  }),
  history_index: (afterSequence = undefined, limit = undefined) => borg.tool("history_index",
    typeof afterSequence === "object" ? toolArguments(afterSequence) : {
      ...(afterSequence === undefined ? {} : {after_sequence: afterSequence}),
      ...(limit === undefined ? {} : {limit}),
    }),
  semantic_search: (query, options = {}) => hostCall("mcp_call", {
    name: "mcp__borg__search_documents",
    arguments: {query, ...options},
  }),
  retrieval_adapter: async (adapterId, query = null) => {
    const spec = await hostCall("retrieval_adapter", {id: adapterId});
    const language = spec?.manifest?.language;
    if (language !== "javascript") {
      throw new Error(`retrieval adapter ${adapterId} uses ${language}; execute it from a matching runtime`);
    }
    const AsyncFunction = Object.getPrototypeOf(async function() {}).constructor;
    const runner = new AsyncFunction("borg", "query", `${spec.source}\nif (typeof retrieve !== "function") throw new Error("retrieve(query) entrypoint is required");\nreturn await retrieve(query);`);
    return jsonSafe(await runner(context.borg, query));
  },
  test_retrieval_adapter: async (adapterId) => {
    const spec = await hostCall("retrieval_adapter", {id: adapterId});
    if (!spec.tests) return {id: adapterId, tested: false, reason: "no tests.source"};
    const AsyncFunction = Object.getPrototypeOf(async function() {}).constructor;
    const runner = new AsyncFunction("borg", `${spec.source}\n${spec.tests}\nif (typeof retrieve !== "function" || typeof test !== "function") throw new Error("retrieve and test entrypoints are required");\nreturn await test(retrieve, borg);`);
    return {id: adapterId, tested: true, passed: true, result: jsonSafe(await runner(context.borg))};
  },
  runtime_status: () => hostCall("runtime_status", {}),
  checkpoint: (key, state) => hostCall("runtime_checkpoint", {key, state}),
  restore: (key) => hostCall("runtime_restore", key === undefined ? {} : {key}),
  write: (path, content, options = {}) => hostCall("write_file", {overwrite: true, ...options, path, content}),
  edit: (path, oldText, newText, options = {}) => hostCall("edit_file", {path, old_text: oldText, new_text: newText, ...options}),
  image: (...paths) => hostCall("inspect_image", {paths: paths.flat().map(String)}),
  tool: (name, arguments_ = {}) => hostCall("borg_tool", {name, arguments: toolArguments(arguments_)}),
  tools: (query = undefined, limit = 10) => hostCall("capabilities", query === undefined ? {} : {query, limit}),
  mcp_tools: () => hostCall("mcp_tools", {}),
  mcp: (name, arguments_ = {}) => hostCall("mcp_call", {name, arguments: arguments_}),
};

function normalizeEnvironmentPart(value) {
  return String(value).replace(/[^A-Za-z0-9_]/g, "_");
}

function normalizeEnvironmentToolName(value) {
  return String(value).replace(/[^A-Za-z0-9_-]/g, "_");
}

borg.harness = Object.assign((arguments_ = {}) => borg.tool("harness", arguments_), {
  list: async (kind = undefined, scope = undefined, limit = 128) => {
    const result = await hostCall("harness", {op: "list", ...(kind === undefined ? {} : {kind}), ...(scope === undefined ? {} : {scope}), limit});
    return result.entries || [];
  },
  overview: (limit = 8) => hostCall("harness", {op: "overview", limit}),
  get: async (kind, id, scope = "local") => (await hostCall("harness", {op: "get", kind, id, scope})).entry || null,
  create: async (kind, title, content, options = {}) => (await hostCall("harness", {op: "create", kind, title, content, scope: options.scope || "local", ...options})).entry,
  update: async (kind, id, fields = {}) => (await hostCall("harness", {op: "update", kind, id, scope: fields.scope || "local", ...fields})).entry,
  delete: (id, kind = undefined, scope = "local") => hostCall("harness", {op: "delete", id, scope, ...(kind === undefined ? {} : {kind})}),
  refine: async (trigger, changes = [], options = {}) => (await hostCall("harness", {op: "refine", trigger, changes: typeof changes === "string" ? [changes] : changes, evidence: options.evidence || "", outcome: options.outcome || "", scope: options.scope || "local"})).refinement,
  plan_refinement: async observation => (await hostCall("harness", {op: "plan_refinement", content: observation})).steps || [],
  rollback: async (steps = 1) => (await hostCall("harness", {op: "rollback", steps})).state,
});

borg.environment = (extensionId, server = undefined) => {
  const prefix = `mcp__${normalizeEnvironmentPart(extensionId)}__${server === undefined ? "" : `${normalizeEnvironmentPart(server)}__`}`;
  return {
    tools: async () => (await borg.mcp_tools()).filter(tool => String(tool.name || "").startsWith(prefix)),
    call: async (tool, arguments_ = {}) => {
      let name = String(tool);
      if (!name.startsWith("mcp__")) {
        const normalized = normalizeEnvironmentToolName(name);
        const matches = (await borg.mcp_tools())
          .filter(candidate => String(candidate.name || "").startsWith(prefix) && (String(candidate.name).endsWith(`__${name}`) || String(candidate.name).endsWith(`__${normalized}`)));
        if (matches.length !== 1) throw new Error(`environment tool ${name} resolved to ${matches.length} tools`);
        name = matches[0].name;
      } else {
        name = normalizeEnvironmentToolName(name);
        if (!name.startsWith(prefix)) {
          throw new Error(`tool ${tool} is outside this environment`);
        }
      }
      return borg.mcp(name, arguments_);
    },
  };
};

borg.storage = (extensionId) => {
  const id = String(extensionId);
  const call = (operation, scope = "session", arguments_ = {}) => hostCall("plugin_store", {
    extension_id: id,
    scope,
    op: operation,
    ...arguments_,
  });
  return {
    get: async (key, scope = "session") => (await call("get", scope, {key})).entry || null,
    list: async (prefix = undefined, scope = "session", limit = 200) => {
      const arguments_ = {limit};
      if (prefix !== undefined && prefix !== null) arguments_.prefix = prefix;
      return (await call("list", scope, arguments_)).entries || [];
    },
    commit: (idempotencyKey, writes = [], artifacts = [], provenance = {}, scope = "session") => call("commit", scope, {
      idempotency_key: idempotencyKey,
      writes,
      artifacts,
      provenance,
    }),
    verifyArtifact: (artifactId, scope = "session") => call("verify_artifact", scope, {artifact_id: artifactId}),
  };
};

const rlm = async (message, options = {}) => {
  const taskName = options.task_name || `runtime-${crypto.randomUUID().slice(0, 12)}`;
  const snapshot = await borg.tool("spawn_agent", {
    task_name: taskName,
    message: String(message),
    ...(options.provider === undefined ? {} : {provider: options.provider}),
    ...(options.model === undefined ? {} : {model: options.model}),
    ...(options.reasoning_effort === undefined ? {} : {reasoning_effort: options.reasoning_effort}),
  });
  const target = snapshot.task_name || snapshot.session_id;
  return {
    ...snapshot,
    snapshot,
    refresh: async () => {
      const agents = await rlm.list();
      return agents.find(agent => agent.session_id === snapshot.session_id) || snapshot;
    },
    followup: message_ => borg.tool("followup_task", {target, message: message_}),
    send: message_ => borg.tool("send_message", {target, message: message_}),
    interrupt: () => borg.tool("interrupt_agent", {target}),
    wait: (timeout_ms = undefined) =>
      borg.tool("wait_agent", timeout_ms === undefined ? {} : {timeout_ms}),
  };
};
rlm.list = async (pathPrefix = undefined) => (await borg.tool("list_agents", pathPrefix === undefined ? {} : {path_prefix: pathPrefix})).agents || [];
rlm.run = rlm;
rlm.list_subagents = rlm.list;
borg.rlm = rlm;
// Any other property is a Borg capability. The bootstrap above installs `borg` on the context; it is not an importable module.
context.borg = new Proxy(borg, {
  get: (target, name) => (Object.hasOwn(target, name) || typeof name !== "string" || name === "then" ? target[name] : (arguments_ = {}) => target.tool(name, arguments_)),
});
const cua = (op, arguments_ = {}) => borg.tool("computer_use", {...arguments_, op});
cua.capabilities = () => cua("capabilities");
cua.list_windows = (display) => cua("list_windows", display ? {display} : {});
cua.screenshot = (scope, window_id, display) => cua("screenshot", {scope, ...(window_id ? {window_id} : {}), ...(display ? {display} : {})});
cua.launch = (argv, options = {}) => cua("launch", {...options, argv});
cua.start_display = (options = {}) => cua("start_display", options);
cua.stop_display = () => cua("stop_display");
cua.attach_display = (display_id) => cua("attach_display", {display_id});
cua.pointer_move = (window_id, dx = 0, dy = 0, options = {}) => cua("pointer_move", {...options, window_id, dx, dy});
cua.observe = (window_id, options = {}) => cua("observe", {...options, window_id});
cua.click = (window_id, element_id, observation_id, options = {}) => cua("click", {...options, window_id, element_id, observation_id});
cua.set_value = (window_id, element_id, observation_id, text, options = {}) => cua("set_value", {...options, window_id, element_id, observation_id, text});
cua.type_text = (window_id, text) => cua("type_text", {window_id, text});
cua.key = (window_id, keys, options = {}) => cua("key", {...options, window_id, keys});
cua.pointer_click = (window_id, options = {}) => cua("pointer_click", {...options, window_id});
cua.scroll = (window_id, dx = 0, dy = 0, options = {}) => cua("scroll", {...options, window_id, dx, dy});
cua.drag = (window_id, from_x, from_y, to_x, to_y, options = {}) => cua("drag", {...options, window_id, from_x, from_y, to_x, to_y});
context.cua = cua;
context.console = runtimeConsole;

function finalExpressionParts(source) {
  const lines = source.replace(/\r\n/g, "\n").split("\n");
  while (lines.length && lines[lines.length - 1].trim() === "") lines.pop();
  if (!lines.length) return null;
  const last = lines[lines.length - 1].trim().replace(/;$/, "");
  if (!last || /^(const|let|var|function|class|if|for|while|try|catch|switch|throw|return)\b/.test(last)) {
    return null;
  }
  // The body keeps its newline so the expression stays on its own line number.
  const body = lines.slice(0, -1).join("\n");
  return {body: body && `${body}\n`, expression: last};
}

async function execute(source, runtime) {
  stdout = "";
  stderr = "";
  context.resultSlot = null;
  let compiled = source;
  if (runtime === "typescript" && typeof Bun !== "undefined" && Bun.Transpiler) {
    if (!tsTranspiler) tsTranspiler = new Bun.Transpiler({loader: "tsx"});
    // Bun can remove a bare final identifier/property read as unused code.
    // Make the completion value observable before transpilation, just as it
    // is in JavaScript mode, so discovery/data expressions retain their value.
    const parts = finalExpressionParts(source);
    const observable = parts ? `${parts.body};resultSlot = (${parts.expression});` : source;
    try {
      compiled = tsTranspiler.transformSync(observable);
    } catch (error) {
      if (!parts) throw error;
      compiled = tsTranspiler.transformSync(source);
    }
  }
  const parts = finalExpressionParts(compiled);
  const synchronous = parts ? `${parts.body};(${parts.expression})` : compiled;
  const asynchronous = parts
    ? `(async () => {${parts.body}return (${parts.expression});})()`
    : `(async () => {${compiled}\n})()`;
  let script;
  let parseError;
  // The last nonblank line is not necessarily one expression: it may
  // contain a sequence of statements. Try the normal program grammar too.
  for (const candidate of parts
    ? [synchronous, asynchronous, compiled, `(async () => {${compiled}\n})()`]
    : [synchronous, asynchronous]) {
    try {
      script = new vm.Script(candidate, {filename: "<borg-runtime>"});
      break;
    } catch (error) {
      if (!(error instanceof SyntaxError)) throw error;
      parseError = error;
    }
  }
  if (!script) throw parseError;
  context.resultSlot = await script.runInContext(context);
  return context.resultSlot;
}

const input = readline.createInterface({input: process.stdin, crlfDelay: Infinity});
input.on("line", async (line) => {
  let message;
  try { message = JSON.parse(line); } catch (_) { return; }
  if (message.type === "host_result") {
    const waiter = pending.get(message.id);
    if (!waiter) return;
    pending.delete(message.id);
    if (message.ok) waiter.resolve(message.result);
    else waiter.reject(new BorgError(message.error || "Borg host call failed"));
    return;
  }
  if (message.type !== "execute") return;
  try {
    stdout = "";
    stderr = "";
    if (message.bootstrap !== undefined && message.bootstrap !== null) restoreNamespace(message.bootstrap);
    const value = await execute(message.code || "", message.runtime || "javascript");
    sendResult(message.id, value);
  } catch (error) {
    send({type: "result", id: message.id, ok: false, error: formatError(error), stdout, stderr});
  }
});
"#;

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn runtime_streams_stdout_before_returning_its_final_result() {
        struct HoldingHost {
            seen: tokio::sync::mpsc::UnboundedSender<String>,
            release: tokio::sync::Notify,
        }
        #[async_trait]
        impl RuntimeHost for HoldingHost {
            async fn call(&self, _: &str, _: Value) -> Result<Value> {
                self.release.notified().await;
                Ok(Value::Null)
            }
            async fn output(&self, output: String) {
                let _ = self.seen.send(output);
            }
        }
        for (language, code) in [
            (
                "python",
                "print('started'); borg.call('hold'); print('finished')",
            ),
            (
                "javascript",
                "console.log('started'); await borg.call('hold'); console.log('finished');",
            ),
        ] {
            let program = if language == "python" {
                "python3"
            } else {
                "bun"
            };
            if std::process::Command::new(program)
                .arg("--version")
                .output()
                .is_err()
            {
                continue;
            }
            let root = tempdir().unwrap();
            let runtime = if language == "python" {
                PersistentRuntimeWorker::for_python(Uuid::new_v4(), root.path().to_path_buf(), None)
            } else {
                PersistentRuntimeWorker::for_bun(Uuid::new_v4(), root.path().to_path_buf(), None)
            };
            let (seen, mut output) = tokio::sync::mpsc::unbounded_channel();
            let host = Arc::new(HoldingHost {
                seen,
                release: tokio::sync::Notify::new(),
            });
            let execution = runtime.execute_as(language, code, Some(5000), host.clone(), None);
            tokio::pin!(execution);
            tokio::select! {
                preview = output.recv() => assert_eq!(preview.as_deref(), Some("started\n")),
                result = &mut execution => panic!("{language} completed before streaming stdout: {result:?}"),
            }
            host.release.notify_one();
            assert_eq!(execution.await.unwrap().stdout, "started\nfinished\n");
            runtime.stop().await;
        }
    }

    #[test]
    fn oversized_results_are_truncated_head_and_tail_instead_of_discarded() {
        let result = PersistentRuntimeResult {
            runtime: "python",
            persistent: true,
            recovered_from_manifest: false,
            execution_count: 1,
            value: json!({"rows": "r".repeat(MAX_RUNTIME_RESULT_BYTES)}),
            stdout: format!(
                "first line\n{}\nlast line",
                "é".repeat(MAX_RUNTIME_RESULT_BYTES)
            ),
            stderr: String::new(),
            namespace_reset: false,
            note: None,
        };
        let bounded = bound_runtime_result(result);
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= MAX_RUNTIME_RESULT_BYTES);
        assert!(bounded.stdout.starts_with("first line"));
        assert!(bounded.stdout.ends_with("last line"));
        assert!(bounded.stdout.contains("bytes truncated of"));
        assert_eq!(bounded.value["truncated"], true);
        assert!(
            bounded.value["preview"]
                .as_str()
                .unwrap()
                .starts_with("{\"rows\"")
        );

        let small = bounded_head_tail("tiny".to_string(), 1024);
        assert_eq!(small, "tiny");
    }

    #[test]
    fn runtime_images_survive_the_text_budget_but_keep_attachment_limits() {
        let image = "a".repeat(2 * MAX_RUNTIME_REQUEST_BYTES);
        let result = PersistentRuntimeResult {
            runtime: "python",
            persistent: true,
            recovered_from_manifest: false,
            execution_count: 1,
            stdout: String::new(),
            stderr: String::new(),
            namespace_reset: false,
            note: None,
            value: json!({"nodes": [], "borg_attachments": [
                {"media_type": "image/png", "data_base64": image},
                {"media_type": "image/png", "data_base64": "b".repeat(7 * MAX_RUNTIME_REQUEST_BYTES)}
            ]}),
        };
        let bounded = bound_runtime_result(result);
        assert_eq!(
            bounded.value["borg_attachments"].as_array().unwrap().len(),
            1
        );
        assert_eq!(bounded.value["borg_attachments"][0]["data_base64"], image);
        assert_eq!(bounded.value["nodes"], json!([]));
        assert!(
            bounded.value["dropped_attachments"]
                .as_array()
                .is_some_and(|notes| !notes.is_empty())
        );
    }

    struct TestHost;

    #[async_trait]
    impl RuntimeHost for TestHost {
        async fn call(&self, operation: &str, arguments: Value) -> Result<Value> {
            match operation {
                "echo" => Ok(arguments),
                "history" => Ok(json!({ "query": arguments, "backend": "test" })),
                "history_index" => Ok(json!({
                    "documents": [],
                    "after_sequence": arguments
                        .get("after_sequence")
                        .cloned()
                        .unwrap_or(json!(0)),
                    "next_after_sequence": arguments
                        .get("after_sequence")
                        .cloned()
                        .unwrap_or(json!(0)),
                    "has_more": false,
                })),
                "mcp_call" => {
                    if arguments.get("name").and_then(Value::as_str)
                        == Some("mcp__borg__search_documents")
                    {
                        Ok(json!({
                            "query": arguments["arguments"]["query"],
                            "hits": [{
                                "document_id": "source-1",
                                "locator": "source-1#chunk-0",
                            "match_mode": "semantic"
                            }]
                        }))
                    } else if arguments.get("name").and_then(Value::as_str)
                        == Some("mcp__surf_lab__lab__step")
                    {
                        Ok(json!({
                            "content": [{"type": "text", "text": "advanced"}]
                        }))
                    } else {
                        bail!("unknown test MCP tool")
                    }
                }
                "mcp_tools" => Ok(json!([
                    {"name": "mcp__surf_lab__lab__step", "inputSchema": {"type": "object"}}
                ])),
                "borg_tool" => match arguments.get("name").and_then(Value::as_str) {
                    Some("spawn_agent") => Ok(json!({
                        "session_id": Uuid::nil(),
                        "task_name": "runtime-child",
                        "status": "starting"
                    })),
                    Some("list_agents") => Ok(json!({"agents": []})),
                    Some("get_goal") => Ok(json!({"source": "adapter"})),
                    Some("history_index") => {
                        self.call("history_index", arguments["arguments"].clone())
                            .await
                    }
                    Some("harness") => self.call("harness", arguments["arguments"].clone()).await,
                    other => bail!("unknown test Borg tool {other:?}"),
                },
                "harness" => Ok(json!({"counts": {"memory": 1}})),
                "retrieval_adapter" => {
                    if arguments.get("id").and_then(Value::as_str) == Some("js-ranker") {
                        Ok(json!({
                            "manifest": {"language": "javascript"},
                            "source": "async function retrieve(query) { return {query, source: (await borg.get_goal()).source}; }",
                            "tests": "async function test(retrieve, borg) { if ((await retrieve('test')).source !== 'adapter' || (await borg.get_goal()).source !== 'adapter') throw new Error('bad adapter'); return {ok: true}; }"
                        }))
                    } else {
                        Ok(json!({
                            "manifest": {"language": "python"},
                            "source": "def retrieve(query):\n    return {'query': query, 'source': 'adapter'}\n",
                            "tests": "def test(retrieve, borg):\n    assert retrieve('test')['source'] == 'adapter'\n    return {'ok': True}\n"
                        }))
                    }
                }
                other => bail!("unknown test operation `{other}`"),
            }
        }
    }

    // The catalog contract crosses Rust and two embedded languages. Generated
    // fake-host calls catch omissions, helper-name collisions and argument loss
    // without performing effects; compiling Rust cannot validate these proxies.
    struct CatalogHost {
        specs: Vec<Value>,
        calls: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl RuntimeHost for CatalogHost {
        async fn call(&self, operation: &str, arguments: Value) -> Result<Value> {
            if operation == "capabilities" {
                return Ok(match arguments["query"].as_str() {
                    Some(query) => Value::Array(
                        self.specs
                            .iter()
                            .filter(|spec| spec["name"].as_str() == Some(query))
                            .take(arguments["limit"].as_u64().unwrap_or(10) as usize)
                            .cloned()
                            .collect(),
                    ),
                    None => Value::Array(self.specs.clone()),
                });
            }
            let (name, arguments) = if operation == "borg_tool" {
                (
                    arguments["name"]
                        .as_str()
                        .context("missing tool name")?
                        .to_owned(),
                    arguments["arguments"].clone(),
                )
            } else {
                (operation.to_owned(), arguments)
            };
            ensure!(
                self.specs.iter().any(|spec| spec["name"] == name),
                "unknown catalog tool `{name}`"
            );
            let call = json!({"name": name, "arguments": arguments});
            self.calls.lock().await.push(call.clone());
            ensure!(arguments["__refuse"] != true, "host refused test call");
            if name == "computer_use" && arguments["op"] == "click" {
                ensure!(
                    arguments["confirmed"] == true,
                    "human confirmation required"
                );
            }
            // Approval is host state, never granted by a field supplied in code.
            ensure!(
                arguments["workflow_approved"] != true,
                "host approval required"
            );
            Ok(call)
        }
    }

    fn catalog_argument(schema: &Value) -> Value {
        if let Some(value) = schema.get("const") {
            return value.clone();
        }
        if let Some(value) = schema["enum"].as_array().and_then(|values| values.first()) {
            return value.clone();
        }
        match schema["type"].as_str() {
            Some("object") => Value::Object(
                schema["properties"]
                    .as_object()
                    .map(|properties| {
                        properties
                            .iter()
                            .map(|(name, field)| (name.clone(), catalog_argument(field)))
                            .collect()
                    })
                    .unwrap_or_default(),
            ),
            Some("array") => json!([catalog_argument(&schema["items"])]),
            Some("boolean") => json!(false),
            Some("integer" | "number") => schema.get("minimum").cloned().unwrap_or(json!(1)),
            Some("string") if schema["format"] == "uuid" => json!(Uuid::nil()),
            Some("string") => json!("probe"),
            _ => Value::Null,
        }
    }

    fn catalog_cases(specs: &[Value]) -> Vec<Value> {
        specs
            .iter()
            .map(|spec| {
                let mut arguments = catalog_argument(&spec["inputSchema"]);
                arguments["action"] = json!("probe");
                json!({"name": spec["name"], "arguments": arguments})
            })
            .collect()
    }

    async fn assert_catalog_proxy(
        runtime: &PersistentRuntimeWorker,
        language: &'static str,
        specs: Vec<Value>,
    ) {
        let host = Arc::new(CatalogHost {
            specs: specs.clone(),
            calls: Mutex::new(Vec::new()),
        });
        let cases = catalog_cases(&specs);
        let encoded = serde_json::to_string(&serde_json::to_string(&cases).unwrap()).unwrap();
        let code = if language == "python" {
            format!(
                r#"import json
proxy_cases = json.loads({encoded})
assert borg.tools() == json.loads({specs})
assert borg.tools('exec_command', limit=1) == [spec for spec in borg.tools() if spec['name'] == 'exec_command']
for case in proxy_cases:
    name, arguments = case['name'], case['arguments']
    assert borg.tool(name, arguments) == case, name
    assert getattr(borg, name)(arguments) == case, name
    assert getattr(borg, name)(**arguments) == case, name
    assert borg.call(name, arguments) == case, name
    assert borg.call(name, **arguments) == case, name
    assert borg.tool(name, **arguments) == case, name
proxy_marker = 42
len(proxy_cases)"#,
                specs = serde_json::to_string(&serde_json::to_string(&specs).unwrap()).unwrap()
            )
        } else {
            format!(
                r#"proxyCases = JSON.parse({encoded});
if (JSON.stringify(await borg.tools()) !== JSON.stringify({specs})) throw new Error('catalog mismatch');
if (JSON.stringify(await borg.tools('exec_command', 1)) !== JSON.stringify((await borg.tools()).filter(spec => spec.name === 'exec_command'))) throw new Error('native discovery mismatch');
for (const case_ of proxyCases) {{
  const {{name, arguments: arguments_}} = case_;
  for (const result of [await borg.tool(name, arguments_), await borg[name](arguments_), await borg.call(name, arguments_)]) {{
    if (JSON.stringify(result) !== JSON.stringify(case_)) throw new Error('argument loss: ' + name);
  }}
}}
proxyMarker = 42;
proxyCases.length"#,
                specs = serde_json::to_string(&specs).unwrap()
            )
        };
        let result = runtime
            .execute_as(language, &code, Some(15_000), host.clone(), None)
            .await
            .unwrap();
        assert_eq!(result.value, json!(cases.len()));
        let calls_per_tool = if language == "python" { 6 } else { 3 };
        let calls = host.calls.lock().await;
        assert_eq!(calls.len(), cases.len() * calls_per_tool);
        for (actual, expected) in calls.chunks(calls_per_tool).zip(&cases) {
            assert!(actual.iter().all(|call| call == expected), "{expected}");
        }
        drop(calls);

        // Invalid argument containers must not turn into empty argument objects,
        // and host errors must retain the typed API in both languages.
        let code = if language == "python" {
            r#"for invalid in [False, 7, 'bad', []]:
    try:
        borg.get_goal(invalid)
        raise AssertionError('invalid arguments accepted')
    except TypeError:
        pass
for arguments in [dict(__refuse=True), dict(op='click', confirmed=False), dict(op='click', confirmed=True, workflow_approved=True)]:
    try:
        borg.computer_use(arguments)
        raise AssertionError('refusal bypassed')
    except borg.BorgError:
        pass
borg.computer_use(op='click', confirmed=True, action='probe')
proxy_marker"#
        } else {
            r#"for (const invalid of [false, 7, 'bad', []]) {
  try { await borg.get_goal(invalid); throw new Error('invalid arguments accepted'); }
  catch (error) { if (error.name !== 'TypeError') throw error; }
}
for (const arguments_ of [{__refuse: true}, {op: 'click', confirmed: false}, {op: 'click', confirmed: true, workflow_approved: true}]) {
  try { await borg.computer_use(arguments_); throw new Error('refusal bypassed'); }
  catch (error) { if (!(error instanceof borg.BorgError)) throw error; }
}
await borg.computer_use({op: 'click', confirmed: true, action: 'probe'});
proxyMarker"#
        };
        let result = runtime
            .execute_as(language, code, Some(15_000), host.clone(), None)
            .await
            .unwrap();
        assert_eq!(result.value, json!(42));
        let calls = host.calls.lock().await;
        assert_eq!(calls.len(), cases.len() * calls_per_tool + 4);
        assert_eq!(
            calls.last().unwrap()["arguments"],
            json!({"op": "click", "confirmed": true, "action": "probe"})
        );
        drop(calls);
        let code = if language == "python" {
            "borg.get_goal(__refuse=True)"
        } else {
            "borg.get_goal({__refuse: true})"
        };
        let error = runtime
            .execute_as(language, code, Some(15_000), host.clone(), None)
            .await
            .unwrap_err();
        assert!(error.is::<RuntimeExecutionError>(), "{error:#}");
        assert!(error.to_string().contains("BorgError"));
        let marker = if language == "python" {
            "proxy_marker"
        } else {
            "proxyMarker"
        };
        assert_eq!(
            runtime
                .execute_as(language, marker, None, host, None)
                .await
                .unwrap()
                .value,
            42
        );
    }

    fn all_tool_catalog() -> Vec<Value> {
        let mut specs = crate::subagents::all_tool_specs_for_tests();
        specs.push(crate::native_context::NativeContext::default().skill_tool_spec());
        // Dynamic MCP and extension names use the same call boundary, without
        // starting an external server or installing a real extension.
        for name in ["mcp__fake__probe", "ext__fake__run", "constructor"] {
            specs.push(json!({"name": name, "inputSchema": {
                "type": "object", "properties": {
                    "arguments": {"type": "object", "properties": {
                        "enabled": {"type": "boolean"},
                        "items": {"type": "array", "items": {"type": "integer"}}
                    }},
                    "name": {"type": "string"}
                }
            }}));
        }
        for name in [
            "context",
            "runtime_exec",
            "harness",
            "exec",
            "exec_command",
            "write_stdin",
            "read_skill",
            "enqueue_runtime_job",
        ] {
            assert!(
                specs.iter().any(|spec| spec["name"] == name),
                "missing catalog tool {name}"
            );
        }
        specs
    }

    #[tokio::test]
    async fn python_proxy_reaches_every_catalog_and_native_tool() {
        if !python_available().await {
            return;
        }
        let root = tempdir().unwrap();
        let runtime = PersistentRuntimeWorker::new(root.path().to_path_buf());
        assert_catalog_proxy(&runtime, "python", all_tool_catalog()).await;
        runtime.stop().await;
    }

    #[tokio::test]
    async fn bun_proxy_reaches_every_catalog_and_native_tool_in_js_and_ts() {
        if !bun_available().await {
            return;
        }
        let root = tempdir().unwrap();
        let runtime =
            PersistentRuntimeWorker::for_bun(Uuid::new_v4(), root.path().to_path_buf(), None);
        for language in ["javascript", "typescript"] {
            assert_catalog_proxy(&runtime, language, all_tool_catalog()).await;
        }
        runtime.stop().await;
    }

    #[tokio::test]
    async fn shipped_python_sdk_reaches_every_catalog_and_native_tool_over_its_socket() {
        if !python_available().await {
            return;
        }
        let root = tempdir().unwrap();
        let runtime = PersistentRuntimeWorker::new(root.path().to_path_buf());
        load_shipped_python_sdk(&runtime).await;
        assert_catalog_proxy(&runtime, "python", all_tool_catalog()).await;
        // Refused/malformed transports have the same typed error contract as
        // host refusals; no real session socket or token enters this worker.
        runtime.execute("for reply in ['array', 'invalid']:\n    try:\n        borg.get_goal(__wire_reply=reply)\n        raise AssertionError('bad response accepted')\n    except borg.BorgError:\n        pass", None, Arc::new(TestHost)).await.unwrap();
        runtime.execute("os.environ['BORG_AGENT_TOOL_TCP'] = '127.0.0.1:0'\ntry:\n    borg.get_goal()\n    raise AssertionError('connection failure ignored')\nexcept borg.BorgError:\n    pass", None, Arc::new(TestHost)).await.unwrap();
        runtime.stop().await;
    }

    #[tokio::test]
    async fn shipped_js_sdk_reaches_every_catalog_and_native_tool_over_its_socket() {
        if !python_available().await || !bun_available().await {
            return;
        }
        let root = tempdir().unwrap();
        let runtime = PersistentRuntimeWorker::new(root.path().to_path_buf());
        load_shipped_python_sdk(&runtime).await;
        let specs = all_tool_catalog();
        let cases = catalog_cases(&specs);
        let host = Arc::new(CatalogHost {
            specs: specs.clone(),
            calls: Mutex::new(Vec::new()),
        });
        let sdk_path = root.path().join("borg-sdk.mjs");
        std::fs::write(&sdk_path, include_str!("clients/js/borg/index.mjs")).unwrap();
        let script = format!(
            r#"import borg from {path};
const cases = {cases};
if (JSON.stringify(await borg.tools()) !== JSON.stringify({specs})) throw new Error('catalog mismatch');
if ((await borg.tools('exec_command', 1))[0].name !== 'exec_command') throw new Error('native discovery');
for (const case_ of cases) {{
  const {{name, arguments: arguments_}} = case_;
  for (const result of [await borg.tool(name, arguments_), await borg[name](arguments_), await borg.call(name, arguments_)]) {{
    if (JSON.stringify(result) !== JSON.stringify(case_)) throw new Error('argument loss: ' + name);
  }}
}}
for (const invalid of [false, 7, 'bad', []]) {{
  try {{ await borg.get_goal(invalid); throw new Error('invalid arguments accepted'); }}
  catch (error) {{ if (error.name !== 'TypeError') throw error; }}
}}
for (const arguments_ of [{{__refuse: true}}, {{op: 'click', confirmed: false}}, {{op: 'click', confirmed: true, workflow_approved: true}}]) {{
  try {{ await borg.computer_use(arguments_); throw new Error('refusal bypassed'); }}
  catch (error) {{ if (!(error instanceof borg.BorgError)) throw error; }}
}}
await borg.computer_use({{op: 'click', confirmed: true, action: 'probe'}});
for (const reply of ['array', 'invalid']) {{
  try {{ await borg.get_goal({{__wire_reply: reply}}); throw new Error('bad response accepted'); }}
  catch (error) {{ if (!(error instanceof borg.BorgError)) throw error; }}
}}
const circular = {{}}; circular.self = circular;
try {{ await borg.get_goal(circular); throw new Error('circular arguments accepted'); }}
catch (error) {{ if (!(error instanceof borg.BorgError)) throw error; }}
process.env.BORG_AGENT_TOOL_TCP = '127.0.0.1:0';
try {{ await borg.get_goal(); throw new Error('connection failure ignored'); }}
catch (error) {{ if (!(error instanceof borg.BorgError)) throw error; }}
console.log(cases.length);"#,
            path = serde_json::to_string(&sdk_path.to_string_lossy()).unwrap(),
            cases = serde_json::to_string(&cases).unwrap(),
            specs = serde_json::to_string(&specs).unwrap(),
        );
        let program = crate::process_environment::resolve_runtime_program(&bun_command());
        let code = format!(
            "import subprocess\n_sdk_process = subprocess.run([{program}, 'run', '-'], input={script}, capture_output=True, text=True, timeout=15)\nassert _sdk_process.returncode == 0, _sdk_process.stderr\nint(_sdk_process.stdout)",
            program = serde_json::to_string(&program.to_string_lossy()).unwrap(),
            script = serde_json::to_string(&script).unwrap()
        );
        assert_eq!(
            runtime
                .execute(&code, Some(20_000), host.clone())
                .await
                .unwrap()
                .value,
            json!(cases.len())
        );
        let calls = host.calls.lock().await;
        assert_eq!(calls.len(), cases.len() * 3 + 4);
        for (actual, expected) in calls[..cases.len() * 3].chunks(3).zip(&cases) {
            assert!(actual.iter().all(|call| call == expected), "{expected}");
        }
        assert_eq!(
            calls.last().unwrap()["arguments"],
            json!({"op": "click", "confirmed": true, "action": "probe"})
        );
        drop(calls);
        runtime.stop().await;
    }

    async fn load_shipped_python_sdk(runtime: &PersistentRuntimeWorker) {
        let source = serde_json::to_string(include_str!("clients/python/borg.py")).unwrap();
        // A private fake socket exercises the installed client protocol, not a
        // monkeypatched _request. The runtime host remains a safe echo/refuser.
        let code = format!(
            r#"import json, os, socket, threading, types
_sdk_transport = borg
_sdk_module = types.ModuleType('borg_sdk_test')
exec({source}, _sdk_module.__dict__)
_sdk_listener = socket.socket()
_sdk_listener.bind(('127.0.0.1', 0))
_sdk_listener.listen()
os.environ.pop('BORG_AGENT_TOOL_SOCKET', None)
os.environ.pop('BORG_AGENT_TOOL_APPROVED', None)
os.environ['BORG_AGENT_TOOL_TCP'] = '127.0.0.1:' + str(_sdk_listener.getsockname()[1])
os.environ['BORG_AGENT_TOOL_TOKEN'] = 'fake-token'
os.environ['BORG_TOOL_CALL_ID'] = 'fake-parent'
def _sdk_serve():
    while True:
        connection, _ = _sdk_listener.accept()
        with connection, connection.makefile('rb') as reader:
            request = json.loads(reader.readline())
            try:
                assert request['token'] == 'fake-token'
                assert request['parent'] == 'fake-parent'
                assert request['workflow_approved'] is False
                wire_reply = request['arguments'].get('__wire_reply')
                if wire_reply:
                    connection.sendall(b'[]\n' if wire_reply == 'array' else b'not-json\n')
                    continue
                name = request['name']
                if name == '__borg_tools':
                    assert request['arguments']['workspace_tools'] is True
                    name = 'capabilities'
                value = _sdk_transport.call(name, request['arguments'])
                reply = {{'result': value}}
            except Exception as error:
                reply = {{'error': str(error)}}
            connection.sendall(json.dumps(reply).encode() + b'\n')
threading.Thread(target=_sdk_serve, daemon=True).start()
borg = _sdk_module"#
        );
        runtime
            .execute(&code, None, Arc::new(TestHost))
            .await
            .unwrap();
    }

    // A reentrant host otherwise deadlocks on the process mutex and eventually
    // destroys the caller's namespace. Exercise the real registry worker, not
    // a proxy string check, and verify that the next execution still has state.
    #[tokio::test]
    async fn reentrant_host_calls_refuse_cycles_without_dropping_the_worker() {
        if !python_available().await {
            return;
        }
        struct ReentrantHost {
            runtime: Arc<PersistentRuntimeWorker>,
            nested_language: &'static str,
        }
        #[async_trait]
        impl RuntimeHost for ReentrantHost {
            async fn call(&self, _: &str, _: Value) -> Result<Value> {
                self.runtime
                    .execute_as(
                        self.nested_language,
                        "marker = 0",
                        None,
                        Arc::new(TestHost),
                        None,
                    )
                    .await?;
                bail!("recursive execution unexpectedly succeeded")
            }
        }
        let root = tempdir().unwrap();
        for language in ["python", "javascript", "typescript"] {
            if language != "python" && !bun_available().await {
                continue;
            }
            let runtime = Arc::new(if language == "python" {
                PersistentRuntimeWorker::new(root.path().to_path_buf())
            } else {
                PersistentRuntimeWorker::for_bun(Uuid::new_v4(), root.path().to_path_buf(), None)
            });
            let host = Arc::new(ReentrantHost {
                runtime: runtime.clone(),
                nested_language: language,
            });
            let code = if language == "python" {
                "marker = 42\nborg.tool('runtime_exec', {'code': 'marker = 0'})"
            } else {
                "marker = 42;\nawait borg.runtime_exec({code: 'marker = 0'})"
            };
            let error = tokio::time::timeout(
                Duration::from_secs(5),
                runtime.execute(code, None, host.clone()),
            )
            .await
            .expect("recursive calls must refuse before blocking")
            .unwrap_err();
            assert!(error.is::<RuntimeExecutionError>(), "{error:#}");
            assert!(
                error
                    .to_string()
                    .contains("cannot re-enter its active worker")
            );
            assert_eq!(
                runtime.execute("marker", None, host).await.unwrap().value,
                42
            );
            runtime.stop().await;
        }
    }

    // The production watcher may move the execution to tokio::spawn before
    // execute_as reaches its ancestry capture (e.g. while waiting on storage).
    // Force that ordering through the real watcher, not a synthetic scope test.
    #[tokio::test]
    async fn runtime_ancestry_survives_watcher_spawn_and_preserves_both_namespaces() {
        if !python_available().await {
            return;
        }
        struct SpawnedHost {
            target: Arc<PersistentRuntimeWorker>,
            code: &'static str,
            nested_host: Arc<dyn RuntimeHost>,
        }
        #[async_trait]
        impl RuntimeHost for SpawnedHost {
            async fn call(&self, _: &str, _: Value) -> Result<Value> {
                let target = self.target.clone();
                let nested_host = self.nested_host.clone();
                let code = self.code;
                let begin = Arc::new(tokio::sync::Notify::new());
                let gate = begin.clone();
                let (finished, result) = tokio::sync::oneshot::channel();
                let execution = inherit_runtime_host_call_chain(async move {
                    gate.notified().await;
                    let output = target
                        .execute(code, None, nested_host)
                        .await
                        .map(|output| output.value);
                    let _ = finished.send(output);
                    Ok(Value::Null)
                });
                let (events, mut notices) = tokio::sync::mpsc::channel(1);
                let watches = crate::watch::Watches::new(
                    crate::native_process::ProcessManager::default(),
                    events,
                    Uuid::new_v4(),
                );
                let background = watches
                    .run_runtime(
                        "test",
                        execution,
                        tokio_util::sync::CancellationToken::new(),
                        Duration::ZERO,
                    )
                    .await?;
                ensure!(
                    background["background"] == true,
                    "test execution must cross the spawn boundary"
                );
                begin.notify_one();
                notices
                    .recv()
                    .await
                    .context("watcher exited without notice")?;
                result.await.context("watcher dropped execution")?
            }
        }
        let root = tempdir().unwrap();
        let python = Arc::new(PersistentRuntimeWorker::new(root.path().to_path_buf()));
        let same_runtime = Arc::new(SpawnedHost {
            target: python.clone(),
            code: "marker = 0",
            nested_host: Arc::new(TestHost),
        });
        let caller = "marker = 42\nborg.runtime_exec(code='marker = 0')";
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            python.execute(caller, None, same_runtime),
        )
        .await
        .expect("spawned recursion must refuse before blocking")
        .unwrap_err();
        assert!(error.is::<RuntimeExecutionError>(), "{error:#}");
        assert!(
            error
                .to_string()
                .contains("cannot re-enter its active worker")
        );
        assert_eq!(
            python
                .execute("marker", None, Arc::new(TestHost))
                .await
                .unwrap()
                .value,
            42
        );
        if bun_available().await {
            let bun = Arc::new(PersistentRuntimeWorker::for_bun(
                Uuid::new_v4(),
                root.path().to_path_buf(),
                None,
            ));
            let cross_runtime = Arc::new(SpawnedHost {
                target: bun.clone(),
                code: "marker = 43;\nmarker",
                nested_host: Arc::new(TestHost),
            });
            assert_eq!(
                tokio::time::timeout(
                    Duration::from_secs(10),
                    python.execute(caller, None, cross_runtime)
                )
                .await
                .unwrap()
                .unwrap()
                .value,
                43,
                "non-cyclic cross-runtime calls remain available"
            );
            let back_to_python = Arc::new(SpawnedHost {
                target: python.clone(),
                code: "marker = 0",
                nested_host: Arc::new(TestHost),
            });
            let cycle = Arc::new(SpawnedHost {
                target: bun.clone(),
                code: "marker = 43;\nawait borg.runtime_exec({code: 'marker = 0'})",
                nested_host: back_to_python,
            });
            let error =
                tokio::time::timeout(Duration::from_secs(10), python.execute(caller, None, cycle))
                    .await
                    .expect("A -> B -> A must refuse after watcher spawning")
                    .unwrap_err();
            assert!(error.is::<RuntimeExecutionError>(), "{error:#}");
            assert!(
                error
                    .to_string()
                    .contains("cannot re-enter its active worker")
            );
            assert_eq!(
                python
                    .execute("marker", None, Arc::new(TestHost))
                    .await
                    .unwrap()
                    .value,
                42
            );
            assert_eq!(
                bun.execute("marker", None, Arc::new(TestHost))
                    .await
                    .unwrap()
                    .value,
                43
            );
            bun.stop().await;
        }
        python.stop().await;
    }

    // SDK socket connections run in a fresh host task, unlike a nested call
    // on the runtime protocol. Only host-captured, validated command context
    // may restore their ancestry; doing so must leave the current worker live.
    #[tokio::test]
    async fn validated_command_ancestry_survives_a_fresh_socket_task() {
        if !python_available().await {
            return;
        }
        struct SocketHost(Arc<PersistentRuntimeWorker>);
        #[async_trait]
        impl RuntimeHost for SocketHost {
            async fn call(&self, _: &str, _: Value) -> Result<Value> {
                let ancestry = capture_runtime_host_call_chain();
                let worker = self.0.clone();
                tokio::spawn(async move {
                    // A new connection gets no implicit Tokio task-local state.
                    assert!(capture_runtime_host_call_chain().0.is_empty());
                    let request = with_runtime_host_call_chain(
                        ancestry,
                        worker.execute("marker = 0", None, Arc::new(TestHost)),
                    );
                    request.await.map(|output| output.value)
                })
                .await?
            }
        }
        let root = tempdir().unwrap();
        let worker = Arc::new(PersistentRuntimeWorker::new(root.path().to_path_buf()));
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            worker.execute(
                "marker = 42\nborg.runtime_exec(code='marker = 0')",
                None,
                Arc::new(SocketHost(worker.clone())),
            ),
        )
        .await
        .expect("restored socket ancestry must refuse before blocking")
        .unwrap_err();
        assert!(error.is::<RuntimeExecutionError>(), "{error:#}");
        assert!(
            error
                .to_string()
                .contains("cannot re-enter its active worker")
        );
        assert_eq!(
            worker
                .execute("marker", None, Arc::new(TestHost))
                .await
                .unwrap()
                .value,
            42
        );
        // An explicit empty context must not erase an already-active caller.
        let error = RUNTIME_HOST_CALL_CHAIN
            .scope(vec![worker.worker_id()], async {
                with_runtime_host_call_chain(
                    RuntimeHostCallChain::default(),
                    worker.execute("marker = 0", None, Arc::new(TestHost)),
                )
                .await
            })
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot re-enter its active worker")
        );
        assert_eq!(
            worker
                .execute("marker", None, Arc::new(TestHost))
                .await
                .unwrap()
                .value,
            42
        );
        worker.stop().await;
    }

    async fn bun_available() -> bool {
        tokio::process::Command::new(bun_command())
            .arg("--version")
            .output()
            .await
            .is_ok_and(|output| output.status.success())
    }

    async fn python_available() -> bool {
        tokio::process::Command::new(std::env::var("BORG_PYTHON_RUNTIME").unwrap_or_else(|_| {
            if cfg!(windows) {
                "python".to_string()
            } else {
                "python3".to_string()
            }
        }))
        .arg("--version")
        .output()
        .await
        .is_ok_and(|output| output.status.success())
    }

    #[test]
    fn persistent_runtime_environment_contains_no_inherited_configuration() {
        let environment = crate::process_environment::sanitized_environment();
        assert_eq!(environment[0].0, "PATH");
        assert!(
            environment
                .iter()
                .all(|(name, _)| !name.starts_with("BORG_"))
        );
        assert!(!environment.iter().any(|(name, _)| *name == "HOME"));
    }

    // An uncaught Python or host-call error must not erase imported modules,
    // functions or partial updates. Check the next call, not merely the error
    // text: compilation and worker-only tests cannot detect host-side teardown.
    #[tokio::test]
    async fn execution_errors_preserve_the_live_python_namespace() {
        if !python_available().await {
            return;
        }
        let root = tempdir().unwrap();
        let runtime =
            PersistentRuntimeWorker::for_python(Uuid::new_v4(), root.path().to_path_buf(), None);
        runtime
            .execute(
                "import math, sys\nvalues = [40]\ndef answer(): return math.floor(values[0]) + 2",
                None,
                Arc::new(TestHost),
            )
            .await
            .unwrap();
        for (code, raised) in [
            (
                "values[0] += 1; print('receipt before error'); print('warning before error', file=sys.stderr); raise ValueError('example')",
                "ValueError: example",
            ),
            (
                "print('receipt before error'); print('warning before error', file=sys.stderr); borg.call('missing', {})",
                "BorgError: unknown test operation `missing`",
            ),
        ] {
            let error = runtime
                .execute(code, None, Arc::new(TestHost))
                .await
                .unwrap_err();
            assert!(error.is::<RuntimeExecutionError>(), "{error:#}");
            // A compiler check cannot cover this worker-protocol/host error
            // path; callers must see receipts even when later code fails.
            let text = error.to_string();
            assert!(text.contains("receipt before error"), "{text}");
            assert!(text.contains("warning before error"), "{text}");
            // The user's frame and the error, not `_run_code` or the client's
            // call/wait plumbing (all `File "<string>"`).
            assert!(
                if raised.starts_with("BorgError:") {
                    text.starts_with(raised) && !text.contains("Traceback")
                } else {
                    text.starts_with(&format!(
                        "Traceback (most recent call last):\n  File \"<borg-runtime>\", line 1, in <module>\n{raised}\n"
                    ))
                },
                "{text}"
            );
            assert_eq!(
                runtime
                    .execute("answer()", None, Arc::new(TestHost))
                    .await
                    .unwrap()
                    .value,
                43
            );
        }
        // Syntax errors do not invalidate an otherwise usable worker either.
        assert!(
            runtime
                .execute("def broken(", None, Arc::new(TestHost))
                .await
                .is_err()
        );
        assert_eq!(
            runtime
                .execute("answer()", None, Arc::new(TestHost))
                .await
                .unwrap()
                .value,
            43
        );
        runtime.stop().await;
    }

    // Child stdin must be EOF, not the runtime transport. Otherwise a pathless
    // rg (or any stdin reader) blocks and can steal later protocol requests.
    #[tokio::test]
    async fn python_children_cannot_consume_runtime_control_input() {
        if !python_available().await {
            return;
        }
        let root = tempdir().unwrap();
        let runtime = PersistentRuntimeWorker::new(root.path().to_path_buf());
        let result = runtime.execute(
            "import subprocess, sys\nmarker = 41\nchild = subprocess.run([sys.executable, '-c', 'import sys; print(repr(sys.stdin.read()))'], capture_output=True, text=True, timeout=2)\nassert child.returncode == 0\nassert child.stdout == chr(39) + chr(39) + chr(10)\nassert sys.stdin.read() == ''\nmarker",
            Some(5_000), Arc::new(TestHost),
        ).await.unwrap();
        assert_eq!(result.value, 41);
        assert_eq!(
            runtime
                .execute(
                    "borg.call('echo', {'answer': marker + 1})",
                    Some(5_000),
                    Arc::new(TestHost)
                )
                .await
                .unwrap()
                .value["answer"],
            42
        );
        runtime.stop().await;
    }

    #[tokio::test]
    async fn a_call_beside_a_busy_worker_runs_at_once_in_a_throwaway_namespace() {
        if !python_available().await {
            return;
        }
        struct HoldingHost {
            entered: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }
        #[async_trait]
        impl RuntimeHost for HoldingHost {
            async fn call(&self, _operation: &str, _arguments: Value) -> Result<Value> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(json!(42))
            }
        }
        let root = tempdir().unwrap();
        let runtime = Arc::new(PersistentRuntimeWorker::new(root.path().to_path_buf()));
        runtime
            .execute("marker = 7", Some(5_000), Arc::new(TestHost))
            .await
            .unwrap();
        let host = Arc::new(HoldingHost {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let (busy_runtime, busy_host) = (runtime.clone(), host.clone());
        let busy = tokio::spawn(async move {
            busy_runtime
                .execute(
                    "held = borg.call('hold', {})\nmarker + held",
                    None,
                    busy_host,
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), host.entered.notified())
            .await
            .unwrap();
        // No action job runs this test's holder, so none is recorded.
        assert_eq!(runtime.active_job(), None);

        let job = Uuid::new_v4();
        let beside = tokio::time::timeout(
            Duration::from_secs(10),
            runtime.execute_beside(
                "python",
                "40 + 2",
                Some(5_000),
                Arc::new(TestHost),
                None,
                job,
            ),
        )
        .await
        .expect("a call beside a busy worker must not queue behind it")
        .unwrap();
        assert_eq!(beside.value, 42);
        assert!(!beside.persistent);
        assert!(beside.note.as_deref().unwrap().contains(&job.to_string()));
        let isolated = runtime
            .execute_beside(
                "python",
                "marker",
                Some(5_000),
                Arc::new(TestHost),
                None,
                job,
            )
            .await;
        assert!(
            isolated.is_err(),
            "the throwaway worker must not see the shared namespace"
        );

        host.release.notify_one();
        assert_eq!(busy.await.unwrap().unwrap().value, 49);
        let shared = runtime
            .execute("marker", Some(5_000), Arc::new(TestHost))
            .await
            .unwrap();
        assert_eq!(shared.value, 7);
        assert!(shared.persistent && shared.note.is_none());
        runtime.stop().await;
    }

    #[tokio::test]
    async fn cancelling_runtime_calls_does_not_kill_other_requests() {
        use crate::SessionStore;
        if !python_available().await {
            return;
        }
        struct HoldingHost {
            entered: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }
        #[async_trait]
        impl RuntimeHost for HoldingHost {
            async fn call(&self, _operation: &str, _arguments: Value) -> Result<Value> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(json!(42))
            }
        }
        let root = tempdir().unwrap();
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let session_id = Uuid::new_v4();
        store.create_session(session_id).await.unwrap();
        let runtime = Arc::new(PersistentRuntimeWorker::for_python(
            session_id,
            root.path().to_path_buf(),
            Some(std::sync::Arc::new(store.clone()) as std::sync::Arc<dyn crate::SessionStore>),
        ));
        let host = Arc::new(HoldingHost {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let active_runtime = runtime.clone();
        let active_host = host.clone();
        let active = tokio::spawn(async move {
            active_runtime
                .execute("answer = borg.call('hold', {})\nanswer", None, active_host)
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), host.entered.notified())
            .await
            .unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let queued = runtime.execute_as(
            "python",
            "answer = 0",
            None,
            Arc::new(TestHost),
            Some(cancel.clone()),
        );
        tokio::pin!(queued);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut queued)
                .await
                .is_err()
        );
        cancel.cancel();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), &mut queued)
                .await
                .unwrap()
                .is_err()
        );
        host.release.notify_one();
        assert_eq!(active.await.unwrap().unwrap().value, 42);
        assert_eq!(
            runtime
                .execute("answer", None, Arc::new(TestHost))
                .await
                .unwrap()
                .value,
            42
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        let active_runtime = runtime.clone();
        let active_host = host.clone();
        let active_cancel = cancel.clone();
        let active = tokio::spawn(async move {
            active_runtime
                .execute_as(
                    "python",
                    "borg.call('hold', {})",
                    None,
                    active_host,
                    Some(active_cancel),
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), host.entered.notified())
            .await
            .unwrap();
        let successor = runtime.execute("40 + 2", None, Arc::new(TestHost));
        tokio::pin!(successor);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut successor)
                .await
                .is_err()
        );
        cancel.cancel();
        let (cancelled, next) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(active, &mut successor)
        })
        .await
        .unwrap();
        assert!(cancelled.unwrap().is_err());
        assert_eq!(next.unwrap().value, 42);
        let manifest = store.runtime_manifest(session_id).await.unwrap().unwrap();
        assert_eq!(
            manifest.execution_count, 4,
            "started cancellations are recorded; queued cancellations are not executions"
        );
        assert_eq!(
            manifest.status,
            crate::session_store::RuntimeManifestStatus::Running
        );
        assert!(
            manifest.last_error.is_none(),
            "cancelled predecessor cannot overwrite the successor's durable result"
        );
        runtime.stop().await;
        scratch.discard().await;
    }

    #[tokio::test]
    async fn python_namespace_survives_multiple_requests() {
        if !python_available().await {
            return;
        }
        let root = tempdir().expect("temporary runtime root");
        let runtime = PersistentRuntimeWorker::new(root.path().to_path_buf());
        let host: Arc<dyn RuntimeHost> = Arc::new(TestHost);
        let first = runtime
            .execute(
                "answer = 40\nanswer = answer + 2\nanswer",
                None,
                Arc::clone(&host),
            )
            .await
            .expect("first Python execution");
        assert_eq!(first.value, json!(42));
        let second = runtime
            .execute("answer += 1\nanswer", None, host)
            .await
            .expect("second Python execution");
        assert_eq!(second.value, json!(43));
        let asynchronous = runtime
            .execute(
                "import asyncio\nasync def bump():\n    await asyncio.sleep(0)\n    return answer + 1\nprint('namespace survives')\nawait bump()",
                None,
                Arc::new(TestHost),
            )
            .await
            .expect("top-level await execution");
        assert_eq!(asynchronous.value, json!(44));
        assert_eq!(asynchronous.stdout, "namespace survives\n");
        let retrieved = runtime
            .execute(
                "borg.retrieval_adapter('ranker', 'needle')",
                None,
                Arc::new(TestHost),
            )
            .await
            .expect("Python retrieval adapter execution");
        assert_eq!(
            retrieved.value,
            json!({"query": "needle", "source": "adapter"})
        );
        let tested = runtime
            .execute(
                "borg.test_retrieval_adapter('ranker')",
                None,
                Arc::new(TestHost),
            )
            .await
            .expect("Python retrieval adapter test execution");
        assert_eq!(tested.value["passed"], true);
        runtime.stop().await;
    }

    #[tokio::test]
    async fn python_worker_restarts_after_managed_process_termination() {
        if !python_available().await {
            return;
        }
        let root = tempdir().expect("temporary runtime root");
        let runtime = PersistentRuntimeWorker::new(root.path().to_path_buf());
        let first = runtime
            .execute("answer = 41\nanswer", None, Arc::new(TestHost))
            .await
            .expect("first Python execution");
        assert_eq!(first.value, json!(41));

        {
            let mut process = runtime.process.lock().await;
            let process = process.as_mut().expect("Python process was started");
            process
                .child
                .start_kill()
                .expect("terminate managed Python process");
            process
                .child
                .wait()
                .await
                .expect("wait for managed Python process");
        }

        let restarted = runtime
            .execute("answer = 42\nanswer", None, Arc::new(TestHost))
            .await
            .expect("runtime should respawn a terminated Python process");
        assert_eq!(restarted.value, json!(42));
        assert!(restarted.namespace_reset, "{:?}", restarted.note);
        runtime.stop().await;
    }

    // A timeout stops the worker. Unless the next result says so, the model
    // sees only NameErrors for everything it defined before.
    #[tokio::test]
    async fn the_first_call_after_a_stopped_worker_reports_the_namespace_reset() {
        if !python_available().await {
            return;
        }
        let root = tempdir().unwrap();
        let runtime = PersistentRuntimeWorker::new(root.path().to_path_buf());
        let host: Arc<dyn RuntimeHost> = Arc::new(TestHost);
        let sleep = "import time\ntime.sleep(30)";
        runtime
            .execute("marker = 1", None, host.clone())
            .await
            .unwrap();
        let timed_out = runtime
            .execute(sleep, Some(300), host.clone())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            timed_out.contains("timed out after 300 ms")
                && timed_out.contains("worker was stopped"),
            "{timed_out}"
        );
        let error = runtime
            .execute("marker", None, host.clone())
            .await
            .unwrap_err();
        assert!(error.is::<RuntimeExecutionError>(), "{error:#}");
        let error = error.to_string();
        assert!(
            error.starts_with("Namespace reset: the previous python worker was stopped at ")
                && error.contains("(runtime_exec timed out after 300 ms)")
                && error.contains("NameError: name 'marker' is not defined"),
            "{error}"
        );
        let next = runtime
            .execute("marker = 2", None, host.clone())
            .await
            .unwrap();
        assert!(
            !next.namespace_reset && next.note.is_none(),
            "reported once"
        );

        runtime
            .execute(sleep, Some(300), host.clone())
            .await
            .unwrap_err();
        let fresh = runtime.execute("40 + 2", None, host).await.unwrap();
        assert_eq!(fresh.value, 42);
        let fresh = serde_json::to_value(&fresh).unwrap();
        assert_eq!(fresh["namespace_reset"], true);
        assert!(
            fresh["note"]
                .as_str()
                .is_some_and(|note| note.contains("re-define what you need")),
            "{fresh}"
        );
        runtime.stop().await;
    }

    #[tokio::test]
    async fn aborting_runtime_exec_task_kills_worker_and_unblocks_next_call() {
        if !python_available().await {
            return;
        }
        let root = tempdir().unwrap();
        let runtime = Arc::new(PersistentRuntimeWorker::new(root.path().to_path_buf()));
        let host = Arc::new(TestHost);

        let initial = runtime
            .execute("import os\nkeep = 99\nos.getpid()", None, host.clone())
            .await
            .unwrap();
        let old_pid = initial.value.as_u64().unwrap() as u32;

        let marker = root.path().join("busy_started");
        let busy_code = format!(
            "import pathlib, time\npathlib.Path({:?}).write_text('1')\ntime.sleep(30)\n",
            marker.to_string_lossy()
        );
        let busy_runtime = runtime.clone();
        let busy_host = host.clone();
        let handle = tokio::spawn(async move {
            busy_runtime
                .execute(&busy_code, Some(30_000), busy_host)
                .await
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(marker.exists(), "worker did not enter busy code");

        // Abort the task directly without cancelling a token, reproducing
        // `running.0.abort()` after the 10 ms cooperative interrupt drain.
        handle.abort();
        let _ = handle.await;

        let fresh = tokio::time::timeout(
            Duration::from_secs(5),
            runtime.execute(
                "import os\n[os.getpid(), 'keep' in globals()]",
                None,
                host.clone(),
            ),
        )
        .await
        .expect("next call must not wedge behind an aborted worker")
        .unwrap();
        let new_pid = fresh.value[0].as_u64().unwrap() as u32;
        assert_ne!(new_pid, old_pid, "aborted worker must be replaced");
        assert_eq!(fresh.value[1], false, "old namespace must be reset");
        assert!(fresh.namespace_reset, "expected namespace_reset: {fresh:?}");
        assert!(
            fresh
                .note
                .as_deref()
                .is_some_and(|note| note.contains("the call was cancelled")),
            "expected cancellation note, got {:?}",
            fresh.note
        );

        #[cfg(unix)]
        {
            let mut gone = false;
            for _ in 0..50 {
                // SAFETY: signal 0 only probes process existence.
                if unsafe { libc::kill(old_pid as libc::pid_t, 0) } != 0 {
                    gone = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(gone, "aborted worker pid {old_pid} was leaked");
        }

        runtime.stop().await;
    }

    #[tokio::test]
    async fn optional_bun_namespace_survives_multiple_requests_and_host_calls() {
        if !tokio::process::Command::new(bun_command())
            .arg("--version")
            .output()
            .await
            .is_ok_and(|output| output.status.success())
        {
            return;
        }
        let root = tempdir().expect("temporary runtime root");
        let runtime =
            PersistentRuntimeWorker::for_bun(Uuid::new_v4(), root.path().to_path_buf(), None);
        let first = runtime
            .execute(
                "answer = 40\nanswer = answer + 2\nanswer",
                None,
                Arc::new(TestHost),
            )
            .await
            .expect("first Bun execution");
        assert_eq!(first.value, json!(42));
        let second = runtime
            .execute("answer += 1\nanswer", None, Arc::new(TestHost))
            .await
            .expect("second Bun execution");
        assert_eq!(second.value, json!(43));
        let host_call = runtime
            .execute(
                "await borg.call('echo', {value: 7})",
                None,
                Arc::new(TestHost),
            )
            .await
            .expect("Bun host call execution");
        assert_eq!(host_call.value, json!({"value": 7}));
        let history_index = runtime
            .execute(
                "borg.history_index(12, 4).then(page => page.next_after_sequence)",
                None,
                Arc::new(TestHost),
            )
            .await
            .expect("Bun history index host call execution");
        assert_eq!(history_index.value, json!(12));
        let semantic = runtime
            .execute(
                "borg.semantic_search('contract risk', {limit: 3}).then(result => result.hits[0].match_mode)",
                None,
                Arc::new(TestHost),
            )
            .await
            .expect("Bun semantic search host call execution");
        assert_eq!(semantic.value, json!("semantic"));
        let typescript = runtime
            .execute_as(
                "typescript",
                "const typedAnswer: number = 41; typedAnswer + 1",
                None,
                Arc::new(TestHost),
                None,
            )
            .await
            .expect("Bun TypeScript execution");
        assert_eq!(typescript.runtime, "typescript");
        assert_eq!(typescript.value, json!(42));
        assert_eq!(
            runtime
                .execute_as("typescript", "typedAnswer", None, Arc::new(TestHost), None)
                .await
                .unwrap()
                .value,
            41
        );
        let retrieved = runtime
            .execute(
                "borg.retrieval_adapter('js-ranker', 'needle')",
                None,
                Arc::new(TestHost),
            )
            .await
            .expect("Bun retrieval adapter execution");
        assert_eq!(
            retrieved.value,
            json!({"query": "needle", "source": "adapter"})
        );
        let tested = runtime
            .execute(
                "borg.test_retrieval_adapter('js-ranker')",
                None,
                Arc::new(TestHost),
            )
            .await
            .expect("Bun retrieval adapter test execution");
        assert_eq!(tested.value["passed"], true);
        struct EffectHost(std::sync::atomic::AtomicUsize);
        #[async_trait]
        impl RuntimeHost for EffectHost {
            async fn call(&self, _: &str, _: Value) -> Result<Value> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Value::Null)
            }
        }
        let effects = Arc::new(EffectHost(std::sync::atomic::AtomicUsize::new(0)));
        assert!(
            runtime
                .execute(
                    "borg.call(\"effect\").then(() => { throw new Error(\"await failed\"); })",
                    None,
                    effects.clone(),
                )
                .await
                .is_err()
        );
        assert_eq!(effects.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        // A Borg refusal is an actionable message, not a code traceback.
        let refused = runtime
            .execute("await borg.call('missing', {})", None, Arc::new(TestHost))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused == "BorgError: unknown test operation `missing`",
            "{refused}"
        );
        assert_eq!(
            runtime
                .execute("answer", None, Arc::new(TestHost))
                .await
                .unwrap()
                .value,
            43
        );
        runtime.stop().await;
    }

    #[tokio::test]
    async fn python_worker_round_trips_host_calls() {
        if !python_available().await {
            return;
        }
        let root = tempdir().expect("temporary runtime root");
        let runtime = PersistentRuntimeWorker::new(root.path().to_path_buf());
        let host: Arc<dyn RuntimeHost> = Arc::new(TestHost);
        let result = runtime
            .execute("borg.call('echo', {'value': 7})", None, host)
            .await
            .expect("host call execution");
        assert_eq!(result.value, json!({"value": 7}));
        let history = runtime
            .execute(
                "borg.history('needle', mode='regex', limit=3)",
                None,
                Arc::new(TestHost),
            )
            .await
            .expect("history host call execution");
        assert_eq!(history.value["backend"], "test");
        assert_eq!(history.value["query"]["text"], "needle");
        assert_eq!(history.value["query"]["mode"], "regex");
        let history_index = runtime
            .execute(
                "borg.history_index(12, 4)['next_after_sequence']",
                None,
                Arc::new(TestHost),
            )
            .await
            .expect("history index host call execution");
        assert_eq!(history_index.value, json!(12));
        let semantic = runtime
            .execute(
                "borg.semantic_search('contract risk', limit=3)",
                None,
                Arc::new(TestHost),
            )
            .await
            .expect("Python semantic search host call execution");
        assert_eq!(semantic.value["hits"][0]["match_mode"], "semantic");
        runtime.stop().await;
    }

    #[tokio::test]
    async fn python_worker_round_trips_concurrent_host_calls() {
        if !python_available().await {
            return;
        }
        let root = tempdir().expect("temporary runtime root");
        let runtime = PersistentRuntimeWorker::new(root.path().to_path_buf());
        let result = runtime
            .execute(
                "from concurrent.futures import ThreadPoolExecutor\nwith ThreadPoolExecutor(max_workers=4) as pool:\n    replies = list(pool.map(lambda value: borg.call('echo', {'value': value}), range(16)))\nreplies",
                Some(5_000),
                Arc::new(TestHost),
            )
            .await
            .expect("concurrent Python host calls retain each caller's reply");
        assert_eq!(
            result.value,
            Value::Array((0..16).map(|value| json!({"value": value})).collect())
        );
        assert_eq!(
            runtime
                .execute("borg.call('echo', {'value': 42})", None, Arc::new(TestHost))
                .await
                .expect("runtime remains usable after concurrent calls")
                .value,
            json!({"value": 42})
        );
        runtime.stop().await;
    }

    #[tokio::test]
    async fn python_runtime_exposes_environment_rlm_and_harness_bridges() {
        if !python_available().await {
            return;
        }
        let root = tempdir().expect("temporary runtime root");
        let runtime = PersistentRuntimeWorker::new(root.path().to_path_buf());
        let result = runtime
            .execute(
                "env = borg.environment('surf-lab', 'lab')\ntools = env.tools()\nresponse = env.step({'ticks': 1})\nchild = await borg.rlm('inspect trajectory')\nsummary = borg.harness.overview()\n{'tool': tools[0]['name'], 'text': response['content'][0]['text'], 'child': child.task_name, 'memory_count': summary['counts']['memory']}",
                None,
                Arc::new(TestHost),
            )
            .await
            .expect("environment, RLM, and harness bridge execution");
        assert_eq!(
            result.value,
            json!({
                "tool": "mcp__surf_lab__lab__step",
                "text": "advanced",
                "child": "runtime-child",
                "memory_count": 1
            })
        );
        runtime.stop().await;
    }

    // A barrier equal to the fan-out proves all host calls enter the host
    // simultaneously rather than running one-by-one behind a serialized loop.
    #[tokio::test]
    async fn parallel_host_calls_execute_concurrently_in_python_and_bun() {
        if !python_available().await {
            return;
        }
        struct BarrierHost {
            barrier: Arc<tokio::sync::Barrier>,
        }
        #[async_trait]
        impl RuntimeHost for BarrierHost {
            async fn call(&self, operation: &str, arguments: Value) -> Result<Value> {
                ensure!(operation == "sync", "unexpected operation {operation}");
                self.barrier.wait().await;
                Ok(arguments)
            }
        }
        let root = tempdir().unwrap();
        let python = PersistentRuntimeWorker::new(root.path().to_path_buf());
        let expected = json!([{"i": 0}, {"i": 1}, {"i": 2}, {"i": 3}]);

        // 1. ThreadPoolExecutor with borg.call
        let host = Arc::new(BarrierHost {
            barrier: Arc::new(tokio::sync::Barrier::new(4)),
        });
        let threads = python
            .execute(
                "from concurrent.futures import ThreadPoolExecutor
with ThreadPoolExecutor(max_workers=4) as pool:
    out = list(pool.map(lambda i: borg.call('sync', {'i': i}), range(4)))
out",
                Some(5_000),
                host,
            )
            .await
            .expect("ThreadPoolExecutor calls must reach host concurrently");
        assert_eq!(threads.value, expected);

        // 2. Pipelined borg.batch with no threads
        let host = Arc::new(BarrierHost {
            barrier: Arc::new(tokio::sync::Barrier::new(4)),
        });
        let batch = python
            .execute(
                "borg.batch([('sync', {'i': i}) for i in range(4)])",
                Some(5_000),
                host,
            )
            .await
            .expect("borg.batch calls must reach host concurrently");
        assert_eq!(batch.value, expected);

        // 3. Async borg.aio with asyncio.gather (and persistent event loop reuse)
        for _ in 0..2 {
            let host = Arc::new(BarrierHost {
                barrier: Arc::new(tokio::sync::Barrier::new(4)),
            });
            let aio = python
                .execute(
                    "import asyncio
await asyncio.gather(*(borg.aio.call('sync', {'i': i}) for i in range(4)))",
                    Some(5_000),
                    host,
                )
                .await
                .expect("borg.aio calls must reach host concurrently");
            assert_eq!(aio.value, expected);
        }

        // 4. Child stdout noise on raw fd 1 cannot corrupt the JSON protocol
        let isolated = python
            .execute(
                r#"import subprocess, sys
subprocess.run([sys.executable, '-c', 'print("raw stdout noise")'], check=True)
borg.call('echo', {'ok': True})"#,
                Some(5_000),
                Arc::new(TestHost),
            )
            .await
            .expect("child fd 1 output must not break JSON protocol");
        assert_eq!(isolated.value, json!({"ok": true}));
        python.stop().await;

        // 5. Bun Promise.all reaches host concurrently
        if bun_available().await {
            let bun =
                PersistentRuntimeWorker::for_bun(Uuid::new_v4(), root.path().to_path_buf(), None);
            let host = Arc::new(BarrierHost {
                barrier: Arc::new(tokio::sync::Barrier::new(4)),
            });
            let js = bun
                .execute(
                    "await Promise.all([0, 1, 2, 3].map(i => borg.call('sync', {i})))",
                    Some(5_000),
                    host,
                )
                .await
                .expect("Bun Promise.all calls must reach host concurrently");
            assert_eq!(js.value, expected);
            bun.stop().await;
        }
    }

    #[tokio::test]
    async fn shipped_python_sdk_reuses_persistent_socket_across_calls() {
        if !python_available().await {
            return;
        }
        let root = tempdir().unwrap();
        let runtime = PersistentRuntimeWorker::new(root.path().to_path_buf());
        let source = serde_json::to_string(include_str!("clients/python/borg.py")).unwrap();
        let code = format!(
            r#"import json, os, socket, threading, types
sdk = types.ModuleType('borg_keepalive_test')
exec({source}, sdk.__dict__)
listener = socket.socket()
listener.bind(('127.0.0.1', 0))
listener.listen()
accepts = [0]
def serve():
    while True:
        try:
            conn, _ = listener.accept()
        except OSError:
            return
        accepts[0] += 1
        with conn, conn.makefile('rb') as reader:
            while True:
                line = reader.readline()
                if not line:
                    break
                req = json.loads(line)
                conn.sendall(json.dumps({{'result': req['arguments']}}).encode() + b'\n')
threading.Thread(target=serve, daemon=True).start()
os.environ.pop('BORG_AGENT_TOOL_SOCKET', None)
os.environ['BORG_AGENT_TOOL_TCP'] = '127.0.0.1:' + str(listener.getsockname()[1])
os.environ['BORG_AGENT_TOOL_TOKEN'] = 'tok'
results = [sdk.call('echo', i=i) for i in range(10)]
listener.close()
{{'count': len(results), 'accepts': accepts[0], 'last': results[-1]['i']}}"#
        );
        let output = runtime
            .execute(&code, Some(5_000), Arc::new(TestHost))
            .await
            .unwrap();
        assert_eq!(output.value, json!({"count": 10, "accepts": 1, "last": 9}));
        runtime.stop().await;
    }

    #[tokio::test]
    async fn registry_reuses_one_runtime_per_session() {
        if !python_available().await {
            return;
        }
        let root = tempdir().expect("temporary runtime root");
        let registry = PersistentRuntimeRegistry::default();
        let session_id = Uuid::new_v4();
        let first = registry
            .python_for_session(session_id, root.path(), None)
            .await;
        let second = registry
            .python_for_session(session_id, root.path(), None)
            .await;
        assert!(Arc::ptr_eq(&first, &second));
    }
}
