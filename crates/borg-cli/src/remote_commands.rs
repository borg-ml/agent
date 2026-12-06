use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::net::IpAddr;
use std::panic::{self, AssertUnwindSafe, PanicHookInfo};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, ensure};
use borg_provider::provider::{
    ClaudeAccountRateLimits, CodexAccountRateLimits, CodexRateLimitWindow,
    read_claude_account_rate_limits, read_codex_account_rate_limits,
};
use borg_remote::{
    AgentTurnExecutor, ApprovalDecision, CodingProvider, EventActor, GoalAction, GoalStatus,
    HostCommand, HostConfig, HostExecutionProfile, HostExecutorFactory, LaunchSession,
    LiveEventQueue, LocalAgentTurnExecutor, LocalSessionControlServer, MessageStatus,
    PermissionMode, PlanItem, PlanItemStatus, PromptDelivery, RecoveryParts, ResponseLanguage,
    SessionConfigAction, SessionEvent, SessionEventKind, SessionGoal, SessionInterrupt,
    SessionState, SessionStatus, SessionStore, SessionWriterLease, SpawnSubagent, SubagentAction,
    SubagentSnapshot, SubagentStatus, TodoAction, default_host_config_path, enroll_host,
    force_terminate_obsolete_local_session_owner, host_launch_is_local_mirror,
    local_session_owner_is_active, local_session_owner_uses_current_binary, login_provider,
    mirror_local_session, obsolete_local_session_owner_pid, probe_capabilities,
    probe_provider_admission_capabilities, provider_credentials_present,
    record_local_session_focus, run_agent_session_with_priority_commands, run_attached_session,
    run_host_with_executor_factory, send_local_session_command, session_control_socket_path,
};
use chrono::{DateTime, Local, TimeZone, Utc};
use futures_util::{FutureExt, StreamExt};
use pulldown_cmark::{Event as MarkdownEvent, Parser as MarkdownParser};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command as TokioCommand};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::agent_config::AgentConfig;
use crate::cli::{LocalAgentCliArgs, RemoteCommand, RemoteDevicesCommand, RemoteSwitchArg};
use crate::dictation::{
    DictationAccelerator, DictationModelId, LocalDictationBackend, LocalDictationConfig,
    LocalDictationRecorder, ensure_backend, parakeet_is_installed,
};
use crate::editor_preferences::{
    ActiveMessageBehavior, CompletionAlertPolicy, ComposerCursorStyle, DiffExpansionPolicy,
    EditorPreferences, IconStyle, LidSleepSetup, ResponseStreaming, ToolClickBehavior,
};
use crate::sleep_inhibitor::{LidSleepStatus, SleepInhibitor, authorize_lid_sleep};
use crate::terminal_ui::{
    BorgTerminal, DictationState, DirectoryOption, ResumeSessionOption, TerminalInputEvent,
    UiAction, discard_pending_terminal_input, icon_style_for_preference, spawn_terminal_io_worker,
};
use borg_ui::localization::UiLanguage;

#[path = "local_server.rs"]
mod local_server;

const MIN_TUI_FPS: u64 = 15;
const MAX_TUI_FPS: u64 = 240;
/// Streaming frames may spend up to half the loop drawing: enough headroom for
/// input and event draining without throttling live text to a crawl.
const STREAMING_DRAW_COST_MULTIPLIER: u32 = 2;
const STREAM_BURST_IDLE_GAP: std::time::Duration = std::time::Duration::from_millis(100);
const ACTIVITY_FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(20);
const TOOL_STARTED_FRAME_MIN_DURATION: std::time::Duration = std::time::Duration::from_millis(150);
const IDLE_FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
const MAX_RENDER_BACKOFF_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
const LOCAL_RESUME_RETRY_INITIAL_DELAY: std::time::Duration = std::time::Duration::from_millis(250);
const LOCAL_RESUME_RETRY_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(5);
const SESSION_HOST_START_NOTICE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
const SESSION_HOST_IDLE_TTL: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const EXTENSION_DISCOVERY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(test)]
const REPLAY_STRESS_EVENT_COUNT: usize = 512;
const RICH_TUI_HISTORY_PAGE_SIZE: usize = 512;
const RICH_TUI_PROMPT_HISTORY_LIMIT: usize = 64;
/// Bounded fan-out for per-child resume reads.
///
/// Matched to the store's connection pool so a large team saturates the
/// available connections without queueing work the store cannot start anyway.
const SUBAGENT_HYDRATION_CONCURRENCY: usize = 4;
type BluDiscoveryResult = Result<(
    crate::extensions::ExtensionCatalog,
    Vec<borg_provider::mcp::ExternalMcpServer>,
    Vec<borg_remote::BluWorkflowDefinition>,
    Option<(AgentConfig, EditorPreferences)>,
)>;
type BluDiscoveryTask = tokio::task::JoinHandle<BluDiscoveryResult>;
type RevertForkTask = tokio::task::JoinHandle<Result<Uuid>>;
type UiInteractionTask = tokio::task::JoinHandle<()>;
type EditorPreferencesTask = tokio::task::JoinHandle<()>;
type PayloadHydrationTask = tokio::task::JoinHandle<()>;
type DictationStartTask = tokio::task::JoinHandle<Result<LocalDictationRecorder>>;
type AgentConfigPollResult = (
    Option<(std::time::SystemTime, u64)>,
    Option<std::result::Result<AgentConfig, String>>,
);
type ProjectionGapRepairTask = tokio::task::JoinHandle<Result<Vec<SessionEvent>>>;
type StaleOwnerHandoffTask = tokio::task::JoinHandle<Result<bool>>;
/// Resume filtering is local and eager, so load enough history to make search useful while
/// keeping picker construction and per-keystroke filtering bounded.
const RESUME_PICKER_SESSION_LIMIT: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptSubmissionKind {
    Send,
    Queue,
}

impl PromptSubmissionKind {
    fn failure_label(self) -> &'static str {
        match self {
            Self::Send => "send the prompt",
            Self::Queue => "queue the prompt",
        }
    }
}

#[derive(Debug)]
struct UiPromptSubmission {
    journal_session_id: Uuid,
    target: Option<Uuid>,
    message_id: Uuid,
    text: String,
    rejected_text: String,
    attachments: Vec<PathBuf>,
    delivery: PromptDelivery,
    command: Option<HostCommand>,
    kind: PromptSubmissionKind,
    started_idle_turn: bool,
}

#[derive(Debug)]
enum UiInteractionOperation {
    Command(Box<HostCommand>),
    Prompt(Box<UiPromptSubmission>),
}

#[derive(Debug)]
enum UiPromptOutcome {
    Routed,
    PersistenceFailed(String),
    CoordinatorClosed,
}

#[derive(Debug)]
enum UiInteractionCompletion {
    Prompt {
        submission: Box<UiPromptSubmission>,
        outcome: UiPromptOutcome,
    },
    CoordinatorClosed,
}

/// Where the latest prompt's time went between Enter and Running, logged once
/// so a slow "starting" phase can be attributed to the loop, the durable
/// admission, the host, or the provider setup.
struct PromptTiming {
    message_id: Uuid,
    enter: Option<std::time::Instant>,
    submitted: std::time::Instant,
    routed: Option<std::time::Instant>,
    host: Option<std::time::Instant>,
    idle: bool,
    delivery: PromptDelivery,
}

impl PromptTiming {
    fn log(&self, running: Option<std::time::Instant>) {
        let ms = |from: std::time::Instant, to: Option<std::time::Instant>| {
            to.map(|to| to.saturating_duration_since(from).as_millis() as u64)
        };
        tracing::info!(
            message_id = %self.message_id,
            idle = self.idle,
            delivery = ?self.delivery,
            enter_to_submit_ms = ?self.enter.map(|enter| self.submitted.saturating_duration_since(enter).as_millis() as u64),
            submit_to_routed_ms = ?ms(self.submitted, self.routed),
            submit_to_host_ms = ?ms(self.submitted, self.host),
            submit_to_running_ms = ?ms(self.submitted, running),
            "prompt start timing"
        );
    }
}

fn spawn_ui_interaction_dispatcher(
    store: Arc<dyn SessionStore>,
    commands: mpsc::Sender<HostCommand>,
) -> (
    mpsc::UnboundedSender<UiInteractionOperation>,
    mpsc::UnboundedReceiver<UiInteractionCompletion>,
    UiInteractionTask,
) {
    let (operation_tx, mut operations) = mpsc::unbounded_channel();
    let (completion_tx, completion_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let mut coordinator_closed = false;
        while let Some(operation) = operations.recv().await {
            match operation {
                UiInteractionOperation::Command(command) => {
                    if !coordinator_closed && commands.send(*command).await.is_err() {
                        coordinator_closed = true;
                        let _ = completion_tx.send(UiInteractionCompletion::CoordinatorClosed);
                    }
                }
                UiInteractionOperation::Prompt(mut submission) => {
                    let outcome = match persist_prompt_admission(
                        store.as_ref(),
                        submission.journal_session_id,
                        submission.message_id,
                        &submission.text,
                        &submission.attachments,
                        submission.delivery,
                    )
                    .await
                    {
                        Ok(()) if coordinator_closed => UiPromptOutcome::CoordinatorClosed,
                        Ok(()) => {
                            let command = submission
                                .command
                                .take()
                                .expect("queued prompt retains its host command");
                            if commands.send(command).await.is_ok() {
                                UiPromptOutcome::Routed
                            } else {
                                coordinator_closed = true;
                                UiPromptOutcome::CoordinatorClosed
                            }
                        }
                        Err(error) => UiPromptOutcome::PersistenceFailed(format!("{error:#}")),
                    };
                    let _ = completion_tx.send(UiInteractionCompletion::Prompt {
                        submission,
                        outcome,
                    });
                }
            }
        }
    });
    (operation_tx, completion_rx, task)
}

fn dispatch_ui_command(
    operations: &mpsc::UnboundedSender<UiInteractionOperation>,
    command: HostCommand,
) -> bool {
    operations
        .send(UiInteractionOperation::Command(Box::new(command)))
        .is_ok()
}

fn dispatch_ui_prompt(
    operations: &mpsc::UnboundedSender<UiInteractionOperation>,
    pending_prompt_ids: &mut HashSet<Uuid>,
    submission: UiPromptSubmission,
) -> std::result::Result<(), Box<UiPromptSubmission>> {
    let message_id = submission.message_id;
    match operations.send(UiInteractionOperation::Prompt(Box::new(submission))) {
        Ok(()) => {
            pending_prompt_ids.insert(message_id);
            Ok(())
        }
        Err(error) => match error.0 {
            UiInteractionOperation::Prompt(submission) => Err(submission),
            UiInteractionOperation::Command(_) => unreachable!("submitted a prompt operation"),
        },
    }
}

/// Once-ever marker recording that Borg has emitted its first-boot desktop
/// notification, so the host terminal's OS-permission prompt is requested a
/// single time rather than on every launch.
fn notification_prime_marker() -> PathBuf {
    std::env::var_os("BORG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".borg")))
        .or_else(|| dirs::home_dir().map(|home| home.join(".borg")))
        .unwrap_or_else(|| PathBuf::from(".borg"))
        .join("state")
        .join("notifications-primed")
}

/// Build the dictation config from the environment, then overlay the saved
/// model/accelerator preferences. Explicit environment overrides still win, so
/// an operator-pinned model or accelerator is never shadowed by the UI choice.
fn dictation_config_with_preferences(preferences: &EditorPreferences) -> LocalDictationConfig {
    let mut config = LocalDictationConfig::from_env();
    if std::env::var_os("BORG_CLI_DICTATION_MODEL_CHOICE").is_none()
        && std::env::var_os("BORG_DICTATION_MODEL_CHOICE").is_none()
        && let Some(model) = preferences
            .presentation
            .dictation_model
            .as_deref()
            .and_then(DictationModelId::from_id)
    {
        config = config.with_model_choice(model);
    }
    if std::env::var_os("BORG_CLI_DICTATION_ACCELERATOR").is_none()
        && let Some(accelerator) = preferences
            .presentation
            .dictation_accelerator
            .as_deref()
            .and_then(DictationAccelerator::from_id)
    {
        config = config.with_accelerator(accelerator);
    }
    config
}

fn spawn_editor_preferences_writer(
    mut previous: EditorPreferences,
) -> (
    mpsc::UnboundedSender<EditorPreferences>,
    mpsc::UnboundedReceiver<String>,
    EditorPreferencesTask,
) {
    let (preferences_tx, mut preferences_rx) = mpsc::unbounded_channel::<EditorPreferences>();
    let (error_tx, error_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        while let Some(mut preferences) = preferences_rx.recv().await {
            while let Ok(latest) = preferences_rx.try_recv() {
                preferences = latest;
            }
            let baseline = previous.clone();
            let next = preferences.clone();
            let result =
                tokio::task::spawn_blocking(move || preferences.save_changes(&baseline)).await;
            if matches!(result, Ok(Ok(()))) {
                previous = next;
            }
            let error = match result {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("Could not save editor preferences: {error:#}")),
                Err(error) => Some(format!("Editor preferences writer failed: {error}")),
            };
            if let Some(error) = error {
                let _ = error_tx.send(error);
            }
        }
    });
    (preferences_tx, error_rx, task)
}

fn dispatch_editor_preferences_save(
    preferences_tx: &mpsc::UnboundedSender<EditorPreferences>,
    preferences: &EditorPreferences,
) -> bool {
    preferences_tx.send(preferences.clone()).is_ok()
}

type PayloadHydrationResult = Result<Vec<(borg_remote::SessionPayloadRef, Vec<u8>)>, String>;

enum ResumeLookupResult {
    Options(std::result::Result<Vec<ResumeSessionOption>, String>),
    Switch(std::result::Result<Uuid, String>),
    Directories(std::result::Result<Vec<DirectoryOption>, String>),
    /// A fresh session created for `/cd`, with the directory it starts in.
    SwitchDirectory(std::result::Result<(Uuid, PathBuf), String>),
}

enum CollaborationTaskResult {
    Started {
        read_only: bool,
        result: Box<std::result::Result<(Child, String, String), String>>,
    },
    Stopped,
}

fn spawn_payload_hydrator(
    store: Arc<dyn SessionStore>,
) -> (
    mpsc::UnboundedSender<Vec<borg_remote::SessionPayloadRef>>,
    mpsc::UnboundedReceiver<PayloadHydrationResult>,
    PayloadHydrationTask,
) {
    let (requests_tx, mut requests_rx) =
        mpsc::unbounded_channel::<Vec<borg_remote::SessionPayloadRef>>();
    let (results_tx, results_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        while let Some(payloads) = requests_rx.recv().await {
            let mut hydrated = Vec::with_capacity(payloads.len());
            let mut failure = None;
            for payload in payloads {
                match store.load_payload(&payload).await {
                    Ok(bytes) => hydrated.push((payload, bytes)),
                    Err(error) => {
                        failure = Some(format!("{error:#}"));
                        break;
                    }
                }
            }
            let result = failure.map_or_else(|| Ok(hydrated), Err);
            if results_tx.send(result).is_err() {
                break;
            }
        }
    });
    (requests_tx, results_rx, task)
}

fn spawn_dictation_start(config: LocalDictationConfig) -> DictationStartTask {
    tokio::task::spawn_blocking(move || LocalDictationRecorder::start(&config))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RevertStartMode {
    ForkNow,
    StopThenFork,
}

fn revert_start_mode(access: LocalSessionAccess, status: SessionStatus) -> RevertStartMode {
    if access.is_attached() || status == SessionStatus::Stopped {
        RevertStartMode::ForkNow
    } else {
        RevertStartMode::StopThenFork
    }
}

fn spawn_revert_fork(
    store: Arc<dyn SessionStore>,
    session_id: Uuid,
    sequence: u64,
) -> RevertForkTask {
    let fork_id = Uuid::new_v4();
    tokio::spawn(async move {
        store.fork_before(session_id, fork_id, sequence).await?;
        Ok(fork_id)
    })
}

fn take_revert_ready_to_fork(
    pending_sequence: &mut Option<u64>,
    status: SessionStatus,
    event_stream_closed: bool,
) -> Option<u64> {
    (event_stream_closed || status == SessionStatus::Stopped)
        .then(|| pending_sequence.take())
        .flatten()
}

fn rich_terminal_can_prompt(stdin_is_terminal: bool, stdout_is_terminal: bool, json: bool) -> bool {
    stdin_is_terminal && stdout_is_terminal && !json
}

#[derive(Default)]
struct TuiCrashContext {
    session_id: Mutex<Option<Uuid>>,
    retry_notice: Mutex<Option<String>>,
    tui_active: Arc<AtomicBool>,
}

impl TuiCrashContext {
    fn set_session_id(&self, session_id: Uuid) {
        *self
            .session_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(session_id);
    }

    fn session_id(&self) -> Option<Uuid> {
        *self
            .session_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set_retry_notice(&self, notice: String) {
        *self
            .retry_notice
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(notice);
    }

    fn has_retry_notice(&self) -> bool {
        self.retry_notice
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    fn take_retry_notice(&self) -> Option<String> {
        self.retry_notice
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

type PanicHook = dyn for<'a> Fn(&PanicHookInfo<'a>) + Send + Sync + 'static;

/// Suppress the default panic report while the rich TUI is live. The terminal
/// is dropped during unwinding, and the caller prints the resume instructions
/// only after that cleanup has completed.
struct TuiPanicHook {
    previous: Arc<Mutex<Option<Box<PanicHook>>>>,
}

impl TuiPanicHook {
    fn install(tui_active: Arc<AtomicBool>) -> Self {
        let previous = Arc::new(Mutex::new(Some(panic::take_hook())));
        let hook_previous = Arc::clone(&previous);
        panic::set_hook(Box::new(move |info| {
            if !tui_active.load(Ordering::Acquire)
                && let Some(previous) = hook_previous
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .as_ref()
            {
                previous(info);
            }
        }));
        Self { previous }
    }
}

impl Drop for TuiPanicHook {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let _ = panic::take_hook();
        let previous = self
            .previous
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(previous) = previous {
            panic::set_hook(previous);
        }
    }
}

pub(crate) async fn run_remote_command(command: RemoteCommand) -> Result<()> {
    match command {
        RemoteCommand::Connect {
            server,
            roots,
            name,
            config,
        } => {
            let config_path = config.unwrap_or_else(default_host_config_path);
            let roots = remote_roots_or_current(roots)?;
            connect_remote_account(&server, name.as_deref(), roots, &config_path).await?;
            install_host_service(&config_path).await?;
        }
        RemoteCommand::Enroll {
            server,
            token,
            token_stdin,
            name,
            roots,
            config,
        } => {
            let config_path = config.unwrap_or_else(default_host_config_path);
            let token = match token {
                Some(token) => token,
                None => {
                    anyhow::ensure!(token_stdin, "an enrollment token is required");
                    read_enrollment_token_from_stdin()?
                }
            };
            let enrolled =
                enroll_host(&server, &token, name.as_deref(), roots, &config_path).await?;
            println!(
                "Enrolled {} as {}. Run `borg remote host` to connect.",
                enrolled.name, enrolled.host_id
            );
            print_relay_fingerprint(&enrolled)?;
        }
        RemoteCommand::Host { config } => {
            let agent_config = AgentConfig::load(None)?;
            crate::updater::spawn_background(agent_config.updates);
            let config_path = config.unwrap_or_else(default_host_config_path);
            println!("Borg Remote host connected from {}", config_path.display());
            run_host_with_executor_factory(&config_path, blu_host_executor_factory()).await?;
        }
        RemoteCommand::Install { config } => {
            let config_path = config.unwrap_or_else(default_host_config_path);
            install_host_service(&config_path).await?;
        }
        RemoteCommand::Sync {
            session,
            config,
            send_pending,
        } => {
            let config = config.unwrap_or_else(default_host_config_path);
            let instances =
                borg_remote::sync_remote_session(&config, session, send_pending).await?;
            println!(
                "{}",
                serde_json::json!({"session_id":session,"instances":instances,"inbox_synced":true,"outbox_synced":send_pending})
            );
        }
        RemoteCommand::Login { provider } => {
            login_command(Some(provider), false, None, None).await?;
        }
        RemoteCommand::Status { roots, config } => {
            let roots = roots
                .into_iter()
                .map(|root| root.canonicalize())
                .collect::<io::Result<Vec<_>>>()
                .context("failed to resolve a remote root")?;
            println!(
                "{}",
                serde_json::to_string_pretty(&probe_capabilities(roots).await)?
            );
            let config_path = config.unwrap_or_else(default_host_config_path);
            print_remote_features(&config_path);
            if config_path.exists() {
                let devices = borg_remote::trust::trusted_devices(&config_path)?;
                if devices.is_empty() {
                    eprintln!(
                        "Warning: no trusted devices are pinned, so this host fully trusts the relay \
                         for admission and owner commands. Pin your devices with \
                         `borg remote devices trust <PUBLIC_KEY>`."
                    );
                } else {
                    eprintln!("Trusted devices (relay verification enforced):");
                    print_trusted_devices(&devices);
                }
            }
        }
        RemoteCommand::Mirror { state, config } => {
            let config_path = config.unwrap_or_else(default_host_config_path);
            let enabled = matches!(state, RemoteSwitchArg::On);
            borg_remote::set_mirror_local_sessions(&config_path, enabled)?;
            eprintln!(
                "{}",
                if enabled {
                    "Interactive local sessions started from now on are mirrored to Borg Remote."
                } else {
                    "Local sessions are no longer mirrored; use /remote in a session to share just that one."
                }
            );
        }
        RemoteCommand::Devices { command, config } => {
            let config_path = config.unwrap_or_else(default_host_config_path);
            match command {
                RemoteDevicesCommand::List => {
                    let devices = borg_remote::trust::trusted_devices(&config_path)?;
                    if devices.is_empty() {
                        eprintln!("No trusted devices pinned; this host fully trusts the relay.");
                    }
                    print_trusted_devices(&devices);
                }
                RemoteDevicesCommand::Trust { public_key, label } => {
                    let label = label.unwrap_or_default();
                    let added =
                        borg_remote::trust::trust_device(&config_path, &public_key, &label)?;
                    let fingerprint = borg_remote::auth::device_fingerprint(
                        &borg_remote::trust::canonical_device_key(&public_key)?,
                    )?;
                    if added {
                        eprintln!(
                            "Trusted {fingerprint}. This host now refuses unsigned owner commands \
                             and devices that are not pinned; a running host applies this within seconds."
                        );
                    } else {
                        eprintln!("{fingerprint} is already trusted.");
                    }
                }
                RemoteDevicesCommand::Untrust { key } => {
                    let removed = borg_remote::trust::untrust_device(&config_path, &key)?;
                    eprintln!(
                        "Untrusted {}; its live connections are closed.",
                        borg_remote::auth::device_fingerprint(&removed.public_key)?
                    );
                    if borg_remote::trust::trusted_devices(&config_path)?.is_empty() {
                        eprintln!(
                            "Warning: no trusted devices remain, so this host fully trusts the relay again."
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// What this machine exposes remotely, on stderr so stdout stays JSON.
fn print_remote_features(config_path: &Path) {
    let config = match borg_remote::read_host_config(config_path) {
        Ok(config) => config,
        Err(_) if !config_path.exists() => {
            eprintln!(
                "Borg Remote: not enrolled. Nothing contacts the relay, mirrors sessions or listens for remote connections."
            );
            return;
        }
        Err(error) => {
            eprintln!("Borg Remote: host config unreadable: {error:#}");
            return;
        }
    };
    eprintln!(
        "Borg Remote: enrolled as {} ({}) with {}; the host tunnel runs while `borg remote host` or its service runs.",
        config.name, config.host_id, config.server
    );
    eprintln!(
        "Local session mirroring: {}",
        if config.mirror_local_sessions {
            "on (`borg remote mirror off` to share only chats where you run /remote)"
        } else {
            "off (`/remote` shares one chat; `borg remote mirror on` shares all)"
        }
    );
    eprintln!(
        "Direct listener: {}",
        config.direct_listener.as_ref().map_or_else(
            || "off".to_string(),
            |listener| listener.bind_address.to_string()
        )
    );
    if let Some(expires) = config.host_token_expires_at {
        eprintln!("Host token expires: {expires} (rotated automatically)");
    }
}

fn print_relay_fingerprint(enrolled: &HostConfig) -> Result<()> {
    println!(
        "Relay key fingerprint: {}",
        borg_remote::auth::device_fingerprint(&enrolled.relay_public_key)?
    );
    if enrolled.trusted_devices.is_empty() {
        println!(
            "No devices are pinned yet, so this host fully trusts the relay. Pin each device you \
             use with `borg remote devices trust <PUBLIC_KEY>` (shown in Borg Remote on that device)."
        );
    }
    if !enrolled.mirror_local_sessions {
        println!(
            "Local sessions are not mirrored: run /remote in a session to share it, or \
             `borg remote mirror on` to share all of them."
        );
    }
    Ok(())
}

fn print_trusted_devices(devices: &[borg_remote::auth::TrustedDevice]) {
    for device in devices {
        let fingerprint = borg_remote::auth::device_fingerprint(&device.public_key)
            .unwrap_or_else(|_| "invalid-key".into());
        let added = chrono::DateTime::from_timestamp(device.added_at, 0)
            .map(|time| time.format("%Y-%m-%d").to_string())
            .unwrap_or_default();
        println!(
            "{fingerprint}  {}  added {added}  {}",
            if device.label.is_empty() {
                "-"
            } else {
                &device.label
            },
            device.public_key
        );
    }
}

fn read_enrollment_token_from_stdin() -> Result<String> {
    if io::stdin().is_terminal() {
        eprint!("Paste the one-time enrollment token, then press Enter: ");
        io::stderr().flush().ok();
    }
    let mut token = String::new();
    io::stdin()
        .read_line(&mut token)
        .context("failed to read the enrollment token from stdin")?;
    let token = token.trim().to_string();
    anyhow::ensure!(!token.is_empty(), "enrollment token from stdin is empty");
    Ok(token)
}

#[derive(Deserialize)]
struct DeviceAuthorization {
    token: String,
    verification_url: String,
    #[serde(default)]
    user_code: Option<String>,
}

#[derive(Deserialize)]
struct DeviceAuthorizationStatus {
    status: String,
}

fn remote_roots_or_current(roots: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if roots.is_empty() {
        Ok(vec![
            std::env::current_dir().context("failed to read the current directory")?,
        ])
    } else {
        Ok(roots)
    }
}

async fn connect_remote_account(
    server: &str,
    name: Option<&str>,
    roots: Vec<PathBuf>,
    config_path: &Path,
) -> Result<()> {
    // Validate before the device token is ever sent to this server.
    let server = borg_remote::validate_server_url(server)?;
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    let response = client
        .post(format!("{server}/api/remote/device-authorizations"))
        .json(&borg_remote::device_authorization_request(name))
        .send()
        .await
        .context("failed to contact Borg")?;
    anyhow::ensure!(
        response.status().is_success(),
        "Borg rejected the remote connection request: {}",
        response.text().await.unwrap_or_default()
    );
    let authorization: DeviceAuthorization = response
        .json()
        .await
        .context("Borg returned an invalid remote connection response")?;
    match &authorization.user_code {
        Some(code) => println!(
            "Sign in to Borg, check the machine details, and enter this code to approve:\n\n  {code}\n\n  {}\n",
            authorization.verification_url
        ),
        None => println!(
            "Sign in to Borg and approve this machine:\n\n  {}\n",
            authorization.verification_url
        ),
    }
    if let Err(error) = open_browser(&authorization.verification_url).await {
        eprintln!("Could not open your browser automatically: {error}");
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
    loop {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "remote connection approval expired; run /remote again"
        );
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let status = client
            .get(format!(
                "{server}/api/remote/device-authorizations/{}",
                urlencoding::encode(&authorization.token)
            ))
            .send()
            .await
            .context("lost contact with Borg while waiting for approval")?;
        if !status.status().is_success() {
            continue;
        }
        match status
            .json::<DeviceAuthorizationStatus>()
            .await?
            .status
            .as_str()
        {
            "approved" => break,
            "expired" => anyhow::bail!("remote connection approval expired; run /remote again"),
            _ => {}
        }
    }
    let enrolled = enroll_host(&server, &authorization.token, name, roots, config_path).await?;
    println!(
        "Connected {} to your Borg account as {}.",
        enrolled.name, enrolled.host_id
    );
    print_relay_fingerprint(&enrolled)?;
    Ok(())
}

fn blu_host_executor_factory() -> HostExecutorFactory {
    Arc::new(|host, launch| {
        let agent_config = AgentConfig::load(None)?;
        let (catalog, extension_servers, extension_workflows) = crate::extensions::discover(
            &launch.cwd,
            &agent_config.capabilities,
            &agent_config.extensions,
        )?;
        let mut servers = agent_config.external_mcp_servers();
        servers.extend(extension_servers);
        let roots = catalog.active_skill_roots();
        let local_settings = agent_config.local_agent_settings()?;
        let reload_cwd = launch.cwd.clone();
        let reload = move || {
            let agent_config = AgentConfig::load(None)?;
            let (catalog, extension_servers, _extension_workflows) = crate::extensions::discover(
                &reload_cwd,
                &agent_config.capabilities,
                &agent_config.extensions,
            )?;
            anyhow::ensure!(
                !catalog.has_errors(),
                "Blu catalog has errors; keeping the remote session's last-known-good snapshot"
            );
            let mut servers = agent_config.external_mcp_servers();
            servers.extend(extension_servers);
            Ok((
                servers,
                catalog.active_skill_roots(),
                catalog.active_workflows(),
                catalog.api_snapshot(),
            ))
        };
        let executor = if launch.provider == CodingProvider::Kimi {
            LocalAgentTurnExecutor::with_model_gateway_and_settings(
                borg_provider::provider::ModelGateway::new(
                    format!(
                        "{}/api/remote/host/kimi/chat/completions",
                        host.server.trim_end_matches('/')
                    ),
                    host.host_token.clone(),
                ),
                local_settings,
            )
        } else {
            LocalAgentTurnExecutor::with_settings(local_settings)
        }
        .with_external_mcp_servers(servers)
        .with_extension_skill_roots(roots)
        .with_extension_workflows(extension_workflows)
        .with_extension_api(catalog.api_snapshot())
        .with_runtime_extension_loader(reload);
        Ok(Arc::new(executor) as Arc<dyn AgentTurnExecutor>)
    })
}

async fn open_browser(url: &str) -> Result<()> {
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(target_os = "windows") {
        ("cmd", vec!["/C", "start", "", url])
    } else {
        ("xdg-open", vec![url])
    };
    // The opener can stay alive as long as the browser does, so reap it in the
    // background rather than blocking approval polling on it.
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .spawn()
        .with_context(|| format!("failed to start {program}"))?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

async fn install_host_service(config_path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        return install_macos_host_service(config_path).await;
    }
    #[cfg(not(target_os = "macos"))]
    install_systemd_host_service(config_path).await
}

#[cfg(target_os = "macos")]
async fn install_macos_host_service(config_path: &Path) -> Result<()> {
    let config: HostConfig = serde_json::from_slice(
        &fs::read(config_path).context("read host config; run `borg remote connect` to enroll")?,
    )?;
    ensure!(
        config.execution_profile == HostExecutionProfile::TrustedUser,
        "macOS remote services support trusted-user hosts only"
    );
    let config_path = config_path.canonicalize()?;
    let executable = std::env::current_exe()?;
    let home = dirs::home_dir().context("cannot locate the user's home directory")?;
    let service_dir = home.join("Library/LaunchAgents");
    fs::create_dir_all(&service_dir)?;
    let label = "ml.borg.remote";
    let service_path = service_dir.join(format!("{label}.plist"));
    let mut environment = serde_json::Map::new();
    for name in [
        "PATH",
        "BORG_HOME",
        "XDG_CONFIG_HOME",
        "CODEX_HOME",
        "CLAUDE_CONFIG_DIR",
    ] {
        if let Ok(value) = std::env::var(name) {
            environment.insert(name.into(), value.into());
        }
    }
    environment.insert("HOME".into(), home.to_string_lossy().into_owned().into());
    let service = serde_json::json!({
        "Label": label,
        "ProgramArguments": [executable, "remote", "host", "--config", config_path],
        "EnvironmentVariables": environment,
        "WorkingDirectory": home,
        "RunAtLoad": true,
        "KeepAlive": true,
        "ThrottleInterval": 5,
        "SoftResourceLimits": { "Core": 0 },
        "HardResourceLimits": { "Core": 0 }
    });
    let mut temporary = tempfile::NamedTempFile::new_in(&service_dir)?;
    serde_json::to_writer(temporary.as_file_mut(), &service)?;
    let status = TokioCommand::new("/usr/bin/plutil")
        .args(["-convert", "xml1"])
        .arg(temporary.path())
        .status()
        .await?;
    ensure!(
        status.success(),
        "failed to generate the Borg LaunchAgent plist"
    );
    temporary.persist(&service_path)?;

    // SAFETY: geteuid has no preconditions and only reads the current user ID.
    let domain = format!("gui/{}", unsafe { libc::geteuid() });
    let target = format!("{domain}/{label}");
    let loaded = TokioCommand::new("/bin/launchctl")
        .args(["print", &target])
        .output()
        .await?
        .status
        .success();
    if loaded {
        let status = TokioCommand::new("/bin/launchctl")
            .args(["bootout", &target])
            .status()
            .await?;
        ensure!(
            status.success(),
            "failed to unload the previous Borg Remote service"
        );
    }
    let status = TokioCommand::new("/bin/launchctl")
        .args(["enable", &target])
        .status()
        .await?;
    ensure!(status.success(), "failed to enable Borg Remote");
    let status = TokioCommand::new("/bin/launchctl")
        .args(["bootstrap", &domain])
        .arg(&service_path)
        .status()
        .await?;
    ensure!(
        status.success(),
        "failed to start Borg Remote; install from a logged-in macOS account"
    );
    println!(
        "Borg Remote is installed and starts automatically at login.\n  {}\nThe Mac must remain logged in and awake for remote access.",
        service_path.display()
    );
    Ok(())
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
async fn install_systemd_host_service(config_path: &Path) -> Result<()> {
    ensure!(
        cfg!(target_os = "linux"),
        "`borg remote install` currently supports Linux systemd user services; run `borg remote host` from your platform's login service"
    );
    ensure!(
        config_path.is_file(),
        "host config does not exist at {}; run `borg remote enroll` first",
        config_path.display()
    );
    let config: HostConfig = serde_json::from_slice(
        &fs::read(config_path)
            .with_context(|| format!("failed to read {}", config_path.display()))?,
    )
    .with_context(|| format!("invalid host config {}", config_path.display()))?;
    let config_path = config_path
        .canonicalize()
        .with_context(|| format!("failed to resolve {}", config_path.display()))?;
    let allowed_networks = if config.execution_profile == HostExecutionProfile::IsolatedHosted {
        isolated_allowed_networks()?
    } else {
        Vec::new()
    };
    let executable = std::env::current_exe().context("failed to locate the borg executable")?;
    let service_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .context("HOME or XDG_CONFIG_HOME is required to install the user service")?
        .join("systemd")
        .join("user");
    fs::create_dir_all(&service_dir)?;
    let service_path = service_dir.join("borg-remote.service");
    let path = std::env::var("PATH").unwrap_or_default();
    let service = host_service_unit(&executable, &config_path, &config, &path, &allowed_networks)?;
    fs::write(&service_path, service)
        .with_context(|| format!("failed to write {}", service_path.display()))?;
    if config.execution_profile == HostExecutionProfile::IsolatedHosted {
        let status = tokio::process::Command::new("systemd-analyze")
            .args(["verify", service_path.to_string_lossy().as_ref()])
            .status()
            .await
            .context("failed to run systemd-analyze verify for isolated hosted service")?;
        ensure!(
            status.success(),
            "systemd-analyze rejected the isolated hosted service unit"
        );
    }
    enable_systemd_user_linger().await?;
    for args in host_service_systemctl_commands() {
        let mut command = tokio::process::Command::new("systemctl");
        command.args(args);
        configure_systemd_user_bus(&mut command);
        let status = command
            .status()
            .await
            .context("failed to run systemctl --user")?;
        anyhow::ensure!(status.success(), "systemctl {} failed", args.join(" "));
    }
    println!(
        "Borg Remote is installed, boot-persistent, and running as a user service.\n  {}",
        service_path.display()
    );
    Ok(())
}

fn host_service_unit(
    executable: &Path,
    config_path: &Path,
    config: &HostConfig,
    path: &str,
    allowed_networks: &[String],
) -> Result<String> {
    let mut service = format!(
        "[Unit]\nDescription=Borg Remote host\nAfter=network-online.target\nWants=network-online.target\nStartLimitIntervalSec=0\n\n[Service]\nType=notify\nNotifyAccess=all\nExecStart={} remote host --config {}\nEnvironment={}\nRestart=always\nRestartSec=5\nWatchdogSec=90\nWatchdogSignal=SIGKILL\nLimitCORE=0\nTimeoutStartSec=120\nTimeoutStopSec=30\n",
        systemd_quote(validated_systemd_value(&executable.to_string_lossy())?),
        systemd_quote(validated_systemd_value(&config_path.to_string_lossy())?),
        systemd_quote(validated_systemd_value(&format!("PATH={path}"))?),
    );
    for name in [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_TYPE",
        "NIRI_SOCKET",
        "SWAYSOCK",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "TERMINAL",
        "BORG_TERMINAL",
    ] {
        if let Some(value) = std::env::var_os(name)
            && let Some(value) = value.to_str()
        {
            let assignment = format!("{name}={value}");
            service.push_str("Environment=");
            service.push_str(&systemd_quote(validated_systemd_value(&assignment)?));
            service.push('\n');
        }
    }

    if config.execution_profile == HostExecutionProfile::IsolatedHosted {
        ensure!(
            !allowed_networks.is_empty(),
            "isolated hosted systemd service requires BORG_HOST_ALLOWED_NETWORKS"
        );
        service.push_str(&format!(
            "NoNewPrivileges=true\n\
PrivateTmp=true\n\
PrivateDevices=true\n\
ProtectSystem=strict\n\
ProtectKernelTunables=true\n\
ProtectKernelModules=true\n\
ProtectControlGroups=true\n\
LockPersonality=true\n\
RestrictSUIDSGID=true\n\
RestrictRealtime=true\n\
CapabilityBoundingSet=\n\
AmbientCapabilities=\n\
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6\n\
CPUAccounting=true\n\
CPUQuota={}%\n\
MemoryAccounting=true\n\
MemoryMax={}\n\
TasksAccounting=true\n\
TasksMax={}\n\
IPAddressDeny=any\n",
            config.resource_limits.max_cpu_percent,
            config.resource_limits.max_memory_bytes,
            config.resource_limits.max_processes,
        ));
        for network in allowed_networks {
            service.push_str("IPAddressAllow=");
            service.push_str(validated_systemd_value(network)?);
            service.push('\n');
        }
        let mut write_paths = vec![
            config_path
                .parent()
                .context("host config has no parent directory")?
                .to_path_buf(),
        ];
        write_paths.extend(config.roots.iter().cloned());
        for path in write_paths {
            ensure!(
                path.is_absolute() && path != Path::new("/"),
                "isolated hosted service refuses a missing, relative, or root filesystem write path: {}",
                path.display()
            );
            service.push_str("ReadWritePaths=");
            service.push_str(&systemd_quote(validated_systemd_value(
                &path.to_string_lossy(),
            )?));
            service.push('\n');
        }
        service.push_str(
            "Environment=\"BORG_HOST_EXECUTION_PROFILE=isolated_hosted\"\n\
Environment=\"BORG_HOST_ISOLATION_ATTESTATION=systemd-user-sandbox-v1\"\n",
        );
    }
    service.push_str("\n[Install]\nWantedBy=default.target\n");
    Ok(service)
}

fn isolated_allowed_networks() -> Result<Vec<String>> {
    let raw = std::env::var("BORG_HOST_ALLOWED_NETWORKS").map_err(|_| {
        anyhow::anyhow!(
            "isolated hosted service requires BORG_HOST_ALLOWED_NETWORKS with Borg/provider/DNS IPs or CIDRs"
        )
    })?;
    parse_isolated_allowed_networks(&raw)
}

fn parse_isolated_allowed_networks(raw: &str) -> Result<Vec<String>> {
    let mut networks = Vec::new();
    for item in raw
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        let (address, prefix) = item
            .split_once('/')
            .map_or((item, None), |(address, prefix)| (address, Some(prefix)));
        let parsed: IpAddr = address
            .parse()
            .with_context(|| format!("invalid isolated host network address `{item}`"))?;
        if let Some(prefix) = prefix {
            let prefix = prefix
                .parse::<u8>()
                .with_context(|| format!("invalid isolated host network prefix `{item}`"))?;
            let maximum = if parsed.is_ipv4() { 32 } else { 128 };
            ensure!(
                prefix <= maximum,
                "isolated host network prefix is outside the address family: {item}"
            );
            ensure!(
                prefix > 0,
                "isolated host network allowlist must not contain a default route: {item}"
            );
            networks.push(format!("{parsed}/{prefix}"));
        } else {
            networks.push(parsed.to_string());
        }
    }
    ensure!(
        !networks.is_empty(),
        "BORG_HOST_ALLOWED_NETWORKS must contain at least one IP address or CIDR"
    );
    Ok(networks)
}

fn validated_systemd_value(value: &str) -> Result<&str> {
    ensure!(
        !value.chars().any(char::is_control),
        "systemd service value contains control characters"
    );
    Ok(value)
}

#[cfg(target_os = "linux")]
fn configure_systemd_user_bus(command: &mut tokio::process::Command) {
    use std::os::unix::fs::MetadataExt;

    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            let home = std::env::var_os("HOME").map(PathBuf::from)?;
            let uid = fs::metadata(home).ok()?.uid();
            let candidate = PathBuf::from(format!("/run/user/{uid}"));
            candidate.is_dir().then_some(candidate)
        });
    let Some(runtime_dir) = runtime_dir else {
        return;
    };
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        command.env("XDG_RUNTIME_DIR", &runtime_dir);
    }
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        let bus = runtime_dir.join("bus");
        if bus.exists() {
            command.env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", bus.display()),
            );
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn configure_systemd_user_bus(_command: &mut tokio::process::Command) {}

#[cfg(target_os = "linux")]
async fn enable_systemd_user_linger() -> Result<()> {
    let user = unsafe { libc::geteuid() }.to_string();
    let status = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        tokio::process::Command::new("loginctl")
            .args(["enable-linger", &user])
            .status(),
    )
    .await
    .context("timed out enabling boot persistence for the Borg Remote user service")?
    .context("failed to run `loginctl enable-linger`")?;
    ensure!(
        status.success(),
        "Borg Remote is installed for this login session, but boot persistence could not be enabled; run `sudo loginctl enable-linger {user}` and retry"
    );

    let output = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        tokio::process::Command::new("loginctl")
            .args(["show-user", &user, "--property=Linger", "--value"])
            .output(),
    )
    .await
    .context("timed out verifying Borg Remote boot persistence")?
    .context("failed to verify Borg Remote boot persistence")?;
    ensure!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "yes",
        "Borg Remote user lingering is not enabled; run `sudo loginctl enable-linger {user}` and retry"
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
async fn enable_systemd_user_linger() -> Result<()> {
    anyhow::bail!("systemd user lingering is supported only on Linux")
}

fn host_service_systemctl_commands() -> [&'static [&'static str]; 4] {
    [
        &["--user", "daemon-reload"],
        &["--user", "reset-failed", "borg-remote.service"],
        &["--user", "enable", "borg-remote.service"],
        &["--user", "restart", "borg-remote.service"],
    ]
}

fn systemd_quote(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
    )
}

pub(crate) async fn run_local_agent(mut args: LocalAgentCliArgs) -> Result<()> {
    if !cfg!(unix) && args.session_host.is_some() {
        anyhow::bail!(
            "detached local session hosts require Unix local session control; run borg in the foreground instead"
        );
    }
    if args.print {
        print_mode_banner();
    }
    let agent_config = AgentConfig::load(args.config.as_deref())?;
    // Provider environment is applied inside each owned session, after resume
    // configuration is resolved and before the server/executor starts.
    crate::updater::spawn_background(agent_config.updates.clone());
    let ephemeral_sessions = args.ephemeral.then(tempfile::tempdir).transpose()?;
    let crash_context = Arc::new(TuiCrashContext::default());
    // Keep this guard outside the caught session future: terminal Drop runs
    // while unwinding, then this guard is restored after catch_unwind returns.
    let _tui_panic_hook = TuiPanicHook::install(Arc::clone(&crash_context.tui_active));
    let detached_session = if should_use_detached_session_host(&args) {
        Some(prepare_detached_session(&args).await?)
    } else {
        None
    };
    let mut selected_session = detached_session;
    let include_initial_host_prompt = if let Some(session_id) = detached_session {
        let store = open_local_session_store().await?;
        store.state(session_id).await?.latest_sequence == 0
    } else {
        false
    };
    let mut restored_prompt = None;
    let mut reusable_terminal = None;
    let mut resume_retry_delay = LOCAL_RESUME_RETRY_INITIAL_DELAY;
    let launch_dir = std::env::current_dir().ok();
    loop {
        // `/cd` moves the viewer; an explicit --cwd must not pull later
        // sessions back to the launch directory.
        if args.cwd.is_some() && std::env::current_dir().ok() != launch_dir {
            args.cwd = None;
        }
        if let Some((session_id, include_initial_prompt)) = detached_host_target(
            detached_session,
            selected_session,
            include_initial_host_prompt,
        ) {
            match ensure_detached_session_host(
                &args,
                session_id,
                include_initial_prompt,
                &mut reusable_terminal,
            )
            .await
            {
                Ok(DetachedHostWait::Detach) => {
                    shutdown_terminal(&mut reusable_terminal, &crash_context.tui_active).await;
                    if !args.ephemeral {
                        println!("\n{}", resume_instructions(session_id, false));
                    }
                    return Ok(());
                }
                Ok(DetachedHostWait::Ready) => {}
                Err(error) if local_resume_error_is_retryable(&error) => {
                    let notice = format!(
                        "Session {session_id} is waiting for its host; retrying in {:.1}s: {error:#}",
                        resume_retry_delay.as_secs_f32()
                    );
                    crash_context.set_retry_notice(notice.clone());
                    show_session_recovery_notice(&mut reusable_terminal, &notice);
                    tokio::time::sleep(resume_retry_delay).await;
                    resume_retry_delay = next_local_resume_retry_delay(resume_retry_delay);
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
        let resume_requested = args.resume.is_some()
            || args.continue_latest
            || selected_session.is_some()
            || args.session_host.is_some();
        let result = AssertUnwindSafe(run_local_agent_session(
            &args,
            selected_session,
            restored_prompt.take(),
            ephemeral_sessions.as_ref().map(tempfile::TempDir::path),
            Arc::clone(&crash_context),
            reusable_terminal.take(),
            None,
        ))
        .catch_unwind()
        .await;
        match result {
            Ok(Ok(Some((next_session, next_prompt, next_terminal)))) => {
                crash_context
                    .tui_active
                    .store(next_terminal.is_some(), Ordering::Release);
                selected_session = Some(next_session);
                restored_prompt = next_prompt;
                reusable_terminal = next_terminal;
                // Back off only when the session came back because of an
                // error. A deliberate relaunch (owner handoff, session
                // switch, reacquired ownership) must not stall the UI.
                if resume_requested && crash_context.has_retry_notice() {
                    tokio::time::sleep(resume_retry_delay).await;
                    resume_retry_delay = next_local_resume_retry_delay(resume_retry_delay);
                } else {
                    resume_retry_delay = LOCAL_RESUME_RETRY_INITIAL_DELAY;
                }
            }
            Ok(Ok(None)) => {
                crash_context.tui_active.store(false, Ordering::Release);
                return Ok(());
            }
            Ok(Err(error))
                if args.session_host.is_some() && local_resume_error_is_retryable(&error) =>
            {
                tracing::error!(session_id = ?args.session_host, error = %error,
                    "detached session host failed; retrying from the durable journal");
                if resume_retry_delay == LOCAL_RESUME_RETRY_INITIAL_DELAY {
                    let _ = writeln!(
                        io::stderr(),
                        "Session host is waiting for recovery: {error:#}"
                    );
                }
                selected_session = args.session_host;
                tokio::time::sleep(resume_retry_delay).await;
                resume_retry_delay = next_local_resume_retry_delay(resume_retry_delay);
            }
            Ok(Err(error)) if resume_requested && local_resume_error_is_retryable(&error) => {
                crash_context.tui_active.store(false, Ordering::Release);
                crash_context.set_retry_notice(format!(
                    "The resumed session is waiting on its journal and Borg is retrying: {error:#}"
                ));
                if selected_session.is_none() {
                    selected_session = args.resume;
                }
                tokio::time::sleep(resume_retry_delay).await;
                resume_retry_delay = next_local_resume_retry_delay(resume_retry_delay);
                continue;
            }
            Ok(Err(error)) if crash_context.tui_active.swap(false, Ordering::AcqRel) => {
                let Some(session_id) = crash_context.session_id() else {
                    return Err(error);
                };
                crash_context.set_retry_notice(format!(
                    "The resumed session hit a transient error and Borg is reconnecting: {error:#}"
                ));
                tokio::time::sleep(resume_retry_delay).await;
                resume_retry_delay = next_local_resume_retry_delay(resume_retry_delay);
                selected_session = Some(session_id);
                continue;
            }
            Ok(Err(error)) => return Err(error),
            Err(payload) if crash_context.tui_active.swap(false, Ordering::AcqRel) => {
                let Some(session_id) = crash_context.session_id() else {
                    panic::resume_unwind(payload);
                };
                println!("{}", resume_instructions(session_id, false));
                return Ok(());
            }
            Err(payload) => panic::resume_unwind(payload),
        };
    }
}

fn detached_host_target(
    initial_session: Option<Uuid>,
    selected_session: Option<Uuid>,
    include_initial_prompt: bool,
) -> Option<(Uuid, bool)> {
    initial_session
        .zip(selected_session)
        .map(|(initial, selected)| (selected, include_initial_prompt && selected == initial))
}

fn should_use_detached_session_host(args: &LocalAgentCliArgs) -> bool {
    cfg!(unix)
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && !args.json
        && !args.print
        && !args.ephemeral
        && !args.gui_owner
        && args.session_host.is_none()
}

/// A relay-launched session belongs to the background host; a launch that a
/// local terminal owner registered for mirroring does not.
async fn owned_by_remote_host(store: &dyn SessionStore, session_id: Uuid) -> Result<bool> {
    Ok(store
        .load_host_launch_metadata(session_id)
        .await?
        .is_some_and(|metadata| !host_launch_is_local_mirror(&metadata)))
}

// Every caller runs on the interactive launch path before the first frame, so
// this must not re-verify a schema that is already current: the extra work
// would stall the menu before it can draw.
async fn open_local_session_store() -> Result<Arc<dyn SessionStore>> {
    // Journal only: these callers read a single session's state to decide what
    // the menu should show, and must not pay to build satellite tiers -- see
    // `OpenSessionStore` for why resolving them is deferred.
    Ok(Arc::clone(
        borg_remote::session_store::factory::open(
            &borg_remote::session_store::factory::SessionStoreConfig::from_env(),
        )
        .await?
        .session(),
    ))
}

async fn prepare_detached_session(args: &LocalAgentCliArgs) -> Result<Uuid> {
    let sessions_dir = default_host_config_path()
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("sessions");
    let store = open_local_session_store().await?;
    let session_id = if let Some(session_id) = args.resume {
        session_id_if_present(store.as_ref(), session_id).await?
    } else if args.continue_latest {
        let cwd = args
            .cwd
            .as_deref()
            .unwrap_or_else(|| Path::new("."))
            .canonicalize()
            .context("current project directory does not exist")?;
        latest_session_id_in_directory(&sessions_dir, store.as_ref(), &cwd)
            .await?
            .context("there are no non-empty local Borg sessions to continue in this directory")?
    } else {
        let session_id = Uuid::new_v4();
        if let Some(workspace_id) = args.workspace {
            store
                .create_session_in_workspace(session_id, workspace_id)
                .await?;
        } else {
            store.create_session(session_id).await?;
        }
        session_id
    };
    Ok(session_id)
}

#[derive(Debug)]
enum DetachedHostWait {
    Ready,
    Detach,
}

async fn ensure_detached_session_host(
    args: &LocalAgentCliArgs,
    session_id: Uuid,
    include_initial_prompt: bool,
    terminal: &mut Option<BorgTerminal>,
) -> Result<DetachedHostWait> {
    let sessions_dir = default_host_config_path()
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("sessions");
    let lock_path = sessions_dir.join(format!("{session_id}.lock"));
    let Some(writer) = SessionWriterLease::try_acquire(&lock_path)? else {
        return Ok(DetachedHostWait::Ready);
    };
    drop(writer);

    let store = open_local_session_store().await?;
    anyhow::ensure!(
        !owned_by_remote_host(store.as_ref(), session_id).await?,
        "this session is owned by the background Borg remote host"
    );

    let diagnostics_path = sessions_dir.join(format!("{session_id}.host.log"));
    let mut diagnostics_options = fs::OpenOptions::new();
    diagnostics_options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        diagnostics_options.mode(0o600);
    }
    let diagnostics_file = diagnostics_options
        .open(&diagnostics_path)
        .context("could not open detached host diagnostics")?;
    if diagnostics_file.metadata()?.len() > 64 * 1024 {
        diagnostics_file.set_len(0)?;
    }
    let diagnostics_start = diagnostics_file.metadata()?.len();
    let executable = detached_host_executable(
        &std::env::current_exe().context("failed to locate the Borg executable")?,
    )?;
    let mut command = TokioCommand::new(&executable);
    command
        .arg("__agent")
        .arg("--session-host")
        .arg(session_id.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(diagnostics_file);
    append_session_host_arguments(&mut command, args, include_initial_prompt)?;
    detach_session_host_command(&mut command);
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to start detached session host with {executable:?}"))?;

    let socket_path = session_control_socket_path(&sessions_dir, session_id);
    let result = wait_for_detached_session_host(
        &mut child,
        || Ok(socket_path.exists() && local_session_owner_is_active(&sessions_dir, session_id)?),
        |terminal| show_session_recovery_notice(terminal,
            &format!("Session {session_id} is still starting or recovering. {} detaches; the host keeps recovering. {}", borg_ui::control_shortcut('c'), session_host_diagnostics(&diagnostics_path, diagnostics_start))),
        SESSION_HOST_START_NOTICE_INTERVAL,
        terminal,
    ).await;
    let result = result.map_err(|error| {
        let detail = session_host_diagnostics(&diagnostics_path, diagnostics_start);
        if detail.is_empty() {
            error
        } else {
            error.context(detail)
        }
    });
    tokio::spawn(async move {
        let status = child.wait().await;
        if !matches!(status, Ok(status) if status.success()) {
            tracing::warn!(?status, diagnostics = %session_host_diagnostics(&diagnostics_path, diagnostics_start),
                "detached session host exited");
        }
    });
    result
}

/// Only explicit force authorizes interrupting a live owner. Unknown identities
/// are left alone, even when their control socket is present.
pub(crate) async fn update_local_workers(force: bool) -> Result<()> {
    let sessions_dir = default_host_config_path()
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("sessions");
    if !sessions_dir.exists() {
        return Ok(());
    }
    let store = open_local_session_store().await?;
    for entry in fs::read_dir(&sessions_dir)? {
        let path = entry?.path();
        let Some(id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".control.owner.json"))
            .and_then(|name| Uuid::parse_str(name).ok())
        else {
            continue;
        };
        let lock_path = sessions_dir.join(format!("{id}.lock"));
        if obsolete_local_session_owner_pid(&sessions_dir, id, &lock_path)?.is_none() {
            continue;
        }
        if !force {
            println!(
                "Session {id} has an older worker. Idle workers upgrade automatically; run `borg update --force` to interrupt busy work."
            );
            continue;
        }
        anyhow::ensure!(
            store.contains_session(id).await?,
            "session {id} has no durable journal; refusing handoff"
        );
        anyhow::ensure!(
            !owned_by_remote_host(store.as_ref(), id).await?,
            "session {id} belongs to a remote host; refusing local handoff"
        );
        let socket = session_control_socket_path(&sessions_dir, id);
        let writer = stop_stale_local_owner_and_acquire(&lock_path, &socket, id).await?;
        drop(writer);
        let args = LocalAgentCliArgs::resume(Some(id));
        let mut terminal = None;
        if let DetachedHostWait::Detach =
            ensure_detached_session_host(&args, id, false, &mut terminal).await?
        {
            println!(
                "Session {id} is still starting its new worker; it keeps recovering in the background. Skipped the remaining sessions; rerun `borg update --force` to continue."
            );
            return Ok(());
        }
        anyhow::ensure!(
            local_session_owner_uses_current_binary(&sessions_dir, id)?,
            "session {id} replacement has not published the installed executable identity"
        );
        println!("Updated local worker for session {id}.");
    }
    Ok(())
}

pub(crate) fn detached_host_executable(current: &Path) -> Result<PathBuf> {
    if current.is_file() {
        return Ok(current.to_path_buf());
    }

    #[cfg(target_os = "linux")]
    {
        // An atomic update unlinks the running inode. Linux then reports its
        // old path with a literal ` (deleted)` suffix, which cannot be spawned.
        if let Some(replacement) = current
            .to_string_lossy()
            .strip_suffix(" (deleted)")
            .map(PathBuf::from)
            .filter(|path| path.is_file())
        {
            return Ok(replacement);
        }

        // If the original path has not been replaced, the live inode can
        // still start a child while this process remains alive.
        let live_executable = PathBuf::from("/proc/self/exe");
        if live_executable.is_file() {
            return Ok(live_executable);
        }
    }

    anyhow::bail!(
        "Borg cannot start a detached session host because its executable is unavailable at {}",
        current.display()
    )
}

fn session_host_diagnostics(path: &Path, launch_offset: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let read_tail = || -> io::Result<String> {
        let mut file = fs::File::open(path)?;
        let start = file
            .metadata()?
            .len()
            .saturating_sub(4096)
            .max(launch_offset);
        file.seek(SeekFrom::Start(start))?;
        let mut tail = Vec::new();
        file.take(4096).read_to_end(&mut tail)?;
        Ok(String::from_utf8_lossy(&tail).trim().to_string())
    };
    read_tail().unwrap_or_else(|error| format!("Host diagnostics unavailable: {error}"))
}

fn show_session_recovery_notice(terminal: &mut Option<BorgTerminal>, notice: &str) {
    tracing::warn!("{notice}");
    if let Some(terminal) = terminal.as_mut() {
        terminal.set_notice(notice);
        if let Err(error) = terminal.draw() {
            tracing::warn!(%error, "could not draw session recovery notice");
        }
    } else {
        eprintln!("{notice}");
    }
}

async fn wait_for_detached_session_host(
    child: &mut Child,
    mut ready: impl FnMut() -> Result<bool>,
    mut waiting: impl FnMut(&mut Option<BorgTerminal>),
    notice_interval: std::time::Duration,
    terminal: &mut Option<BorgTerminal>,
) -> Result<DetachedHostWait> {
    let mut last_ctrl_c = None;
    let mut next_notice = tokio::time::Instant::now() + notice_interval;
    loop {
        if let Some(status) = child.try_wait()? {
            if matches!(ready(), Ok(true)) {
                return Ok(DetachedHostWait::Ready);
            }
            anyhow::bail!("detached session host exited during startup with {status}");
        }
        let readiness = ready();
        if matches!(readiness, Ok(true)) {
            return Ok(DetachedHostWait::Ready);
        }
        // A live child may be replaying a large journal or waiting for storage.
        // Timing out here strands it and lets a retry launch a second child.
        if tokio::time::Instant::now() >= next_notice {
            if let Err(error) = readiness {
                tracing::warn!(%error, "could not check detached session host readiness; retaining live child");
            }
            waiting(terminal);
            next_notice = tokio::time::Instant::now() + notice_interval;
        }
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
            _ = tokio::signal::ctrl_c(), if terminal.is_none() => {
                return Ok(DetachedHostWait::Detach);
            }
            event = recv_terminal_event(terminal), if terminal.is_some() => {
                let Some(Ok(event)) = event else {
                    return Ok(DetachedHostWait::Detach);
                };
                let tui = terminal.as_mut().expect("recovery terminal");
                let draft = tui.composer_draft();
                match tui.handle_event(event)? {
                    UiAction::Quit => return Ok(DetachedHostWait::Detach),
                    UiAction::Interrupt { .. } => {
                        if repeated_ctrl_c(&mut last_ctrl_c, std::time::Instant::now()) {
                            return Ok(DetachedHostWait::Detach);
                        }
                        tui.set_notice(format!(
                            "Host is recovering. Press {} again to detach without stopping the host.",
                            borg_ui::control_shortcut('c')
                        ));
                    }
                    UiAction::Submit { .. } => {
                        if let Some((text, attachments)) = draft {
                            tui.restore_composer(text, attachments);
                        }
                        tui.set_notice("Host is recovering; your draft has not been submitted.");
                    }
                    _ => {}
                }
                if let Err(error) = tui.draw() {
                    tracing::warn!(%error, "could not redraw recovering terminal");
                }
            }
        }
    }
}

fn append_session_host_arguments(
    command: &mut TokioCommand,
    args: &LocalAgentCliArgs,
    include_initial_prompt: bool,
) -> Result<()> {
    let implicit_cwd = (include_initial_prompt && args.cwd.is_none())
        .then(std::env::current_dir)
        .transpose()
        .context("current project directory does not exist")?;
    if let Some(cwd) = args.cwd.as_ref().or(implicit_cwd.as_ref()) {
        command.arg("--cwd").arg(cwd);
    }
    if let Some(provider) = args.provider {
        command.arg("--provider").arg(provider_argument(provider));
    }
    if let Some(model) = args.model.as_ref() {
        command.arg("--model").arg(model);
    }
    if let Some(effort) = args.effort.as_ref() {
        command.arg("--effort").arg(effort);
    }
    if args.fast {
        command.arg("--fast");
    }
    if args.ultrafast {
        command.arg("--ultrafast");
    }
    if let Some(config) = args.config.as_ref() {
        command.arg("--config").arg(config);
    }
    command
        .arg("--permission")
        .arg(permission_argument(args.permission));
    if args.local_only {
        command.arg("--local-only");
    }
    if include_initial_prompt {
        if let Some(peer) = args.peer_provider {
            command.arg("--peer-provider").arg(provider_argument(peer));
            if let Some(model) = args.peer_model.as_ref() {
                command.arg("--peer-model").arg(model);
            }
            if let Some(effort) = args.peer_effort.as_ref() {
                command.arg("--peer-effort").arg(effort);
            }
        }
        if !args.prompt.is_empty() {
            command.arg("--").args(&args.prompt);
        }
    }
    Ok(())
}

fn provider_argument(provider: crate::cli::RemoteProviderArg) -> &'static str {
    use crate::cli::RemoteProviderArg;
    match provider {
        RemoteProviderArg::Codex => "codex",
        RemoteProviderArg::Claude => "claude",
        RemoteProviderArg::Gemini => "gemini",
        RemoteProviderArg::Anthropic => "anthropic",
        RemoteProviderArg::OpenCode => "open-code",
        RemoteProviderArg::Kimi => "kimi",
        RemoteProviderArg::Glm => "glm",
        RemoteProviderArg::Qwen => "qwen",
        RemoteProviderArg::Grok => "grok",
        RemoteProviderArg::Muse => "muse",
        RemoteProviderArg::OpenRouter => "open-router",
        RemoteProviderArg::OpenAiCompatible => "open-ai-compatible",
    }
}

fn permission_argument(permission: crate::cli::RemotePermissionArg) -> &'static str {
    use crate::cli::RemotePermissionArg;
    match permission {
        RemotePermissionArg::FullAccess => "full-access",
        RemotePermissionArg::Auto => "auto",
        RemotePermissionArg::Manual => "manual",
    }
}

#[cfg(unix)]
fn detach_session_host_command(command: &mut TokioCommand) {
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(windows)]
fn detach_session_host_command(command: &mut TokioCommand) {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    command.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
}

#[cfg(not(any(unix, windows)))]
fn detach_session_host_command(_command: &mut TokioCommand) {}

fn print_mode_banner() {
    #[cfg(unix)]
    let terminal = "/dev/tty";
    #[cfg(windows)]
    let terminal = "CONOUT$";

    if let Ok(mut terminal) = fs::OpenOptions::new().write(true).open(terminal) {
        let _ = writeln!(terminal, "Borg Agent v{}", env!("CARGO_PKG_VERSION"));
    }
}

pub(crate) async fn print_local_workspaces(json: bool) -> Result<()> {
    let config = borg_remote::session_store::factory::SessionStoreConfig::from_env();
    // The configured URL names a server that is expected to be there, so it is
    // always consulted and a connection failure is reported rather than
    // silently shown as "no workspaces".
    let workspaces = {
        let resolved = borg_remote::session_store::factory::open_resolved(&config).await?;
        let display_name = std::env::var("USER").unwrap_or_else(|_| "Local user".to_string());
        resolved
            .workspace()
            .list_workspaces_for_participant(borg_remote::local_human_participant_id(&display_name))
            .await?
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&workspaces)?);
    } else if workspaces.is_empty() {
        println!("No local multiplayer workspaces.");
    } else {
        for workspace in workspaces {
            println!("{}  {}", workspace.id, workspace.name);
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalSessionAccess {
    Owned,
    Attached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionSwitch {
    StopOwnedSession,
    DetachViewer,
}

/// Durable session projection advanced by the same ordered event stream the
/// local TUI consumes.
///
/// The durable projection can be ahead of this stream because the session actor
/// commits an event before forwarding it. Keeping a delivery-aligned projection
/// prevents an asynchronous store read from moving the UI backward or forward
/// across events it has not rendered yet.
struct DeliveredSessionProjection {
    state: SessionState,
}

impl DeliveredSessionProjection {
    fn new(state: SessionState) -> Self {
        Self { state }
    }

    fn observe(&mut self, event: &SessionEvent) -> Result<()> {
        if event.sequence > 0 {
            self.state.apply(event)?;
        } else if let SessionEventKind::ContextWindowUpdated {
            context_tokens,
            context_window_tokens,
        } = &event.kind
        {
            // Context-window updates are coalesced live state. They deliberately
            // do not consume a durable sequence, but history reprojection still
            // needs the latest value already delivered to this TUI.
            self.state.usage.context_tokens = Some(*context_tokens);
            self.state.usage.context_window_tokens = Some(*context_window_tokens);
        }
        Ok(())
    }

    fn state(&self) -> &SessionState {
        &self.state
    }
}

/// Most events pulled ahead of rendering. Past it the channel's backpressure
/// applies again, so a stalled loop still slows a flooding producer.
const LIVE_EVENT_QUEUE_LIMIT: usize = 4_096;

// Conflate the ready window without chasing a continuously refilled receiver.
fn pull_ready_session_events(
    queued: &mut LiveEventQueue,
    events: &mut mpsc::Receiver<SessionEvent>,
) {
    let ready = events
        .len()
        .min(LIVE_EVENT_QUEUE_LIMIT.saturating_sub(queued.len()));
    let started = std::time::Instant::now();
    for _ in 0..ready {
        if started.elapsed() >= std::time::Duration::from_millis(2) {
            break;
        }
        let Ok(event) = events.try_recv() else { break };
        queued.push_back(event);
    }
}

// Apply events independently of painting, but yield to keys and timers
// after a bounded burst. Repairs retain priority over the live channel.
fn next_ready_session_event(
    queued: &mut LiveEventQueue,
    events: &mut mpsc::Receiver<SessionEvent>,
    started: std::time::Instant,
    drained: usize,
) -> Option<SessionEvent> {
    if drained >= 256 || started.elapsed() >= std::time::Duration::from_millis(2) {
        return None;
    }
    pull_ready_session_events(queued, events);
    queued.pop_front()
}

async fn load_projection_gap(
    store: Arc<dyn SessionStore>,
    mut after: u64,
    event: SessionEvent,
) -> Result<Vec<SessionEvent>> {
    let mut events = Vec::new();
    while event.sequence > after.saturating_add(1) {
        let remaining = event.sequence - after - 1;
        let missing = store
            .events_after(event.session_id, after, remaining.min(1_024) as usize)
            .await?;
        anyhow::ensure!(
            !missing.is_empty(),
            "session projection could not repair the durable gap after {after} before {}",
            event.sequence
        );
        for missing_event in missing {
            anyhow::ensure!(
                missing_event.sequence == after.saturating_add(1),
                "session projection repair expected sequence {}, received {}",
                after.saturating_add(1),
                missing_event.sequence
            );
            after = missing_event.sequence;
            events.push(missing_event);
        }
    }
    events.push(event);
    Ok(events)
}

impl LocalSessionAccess {
    fn is_attached(self) -> bool {
        self == Self::Attached
    }

    fn switch(self, status: SessionStatus, work_active: bool) -> Result<SessionSwitch> {
        match self {
            Self::Attached => Ok(SessionSwitch::DetachViewer),
            Self::Owned if status == SessionStatus::Ready && work_active => {
                anyhow::bail!(
                    "Background jobs are still running; wait for them or explicitly stop the session before switching."
                )
            }
            Self::Owned
                if matches!(
                    status,
                    SessionStatus::Starting
                        | SessionStatus::Running
                        | SessionStatus::WaitingForApproval
                ) =>
            {
                anyhow::bail!("Interrupt the current turn before resuming another session.")
            }
            Self::Owned => Ok(SessionSwitch::StopOwnedSession),
        }
    }
}

fn root_background_work_is_active(state: &SessionState) -> bool {
    !state.active_processes.is_empty() || state.watches.iter().any(|watch| watch.running)
}

fn passive_owner_stop_is_safe(
    status: SessionStatus,
    state: &SessionState,
    subagents_working: bool,
) -> bool {
    status == SessionStatus::Ready && !subagents_working && !root_background_work_is_active(state)
}

fn stale_local_owner_can_handoff(state: &SessionState, subagents_working: bool) -> bool {
    !subagents_working
        && !root_background_work_is_active(state)
        && matches!(
            state.status,
            Some(SessionStatus::Ready | SessionStatus::Stopped)
        )
}

fn session_has_pending_work(state: &SessionState) -> bool {
    matches!(
        state.status.unwrap_or(SessionStatus::Starting),
        SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingForApproval
    ) || root_background_work_is_active(state)
        || state
            .goal
            .as_ref()
            .is_some_and(|goal| goal.status == GoalStatus::Active)
        || state.usage_limit_retry.is_some()
        || state.pending_approval_id.is_some()
        || state.pending_provider_interaction_id.is_some()
}

async fn local_subagents_are_idle(store: &dyn SessionStore, session_id: Uuid) -> Result<bool> {
    let agents = latest_subagent_snapshots(&store.team_roster(session_id).await?);
    for agent in agents {
        if session_has_pending_work(&store.state(agent.session_id).await?) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn session_host_is_idle(
    state: &SessionState,
    prompt_submission_pending: bool,
    viewers_attached: bool,
) -> bool {
    state.status == Some(SessionStatus::Ready)
        && !session_has_pending_work(state)
        && !prompt_submission_pending
        && !viewers_attached
}

async fn session_host_idle_timeout(
    store: &dyn SessionStore,
    session_id: Uuid,
    state: &SessionState,
    prompt_submission_pending: bool,
    viewers_attached: bool,
    idle_since: &mut Option<tokio::time::Instant>,
) -> Result<bool> {
    if !session_host_is_idle(state, prompt_submission_pending, viewers_attached) {
        *idle_since = None;
        return Ok(false);
    }
    if idle_since
        .get_or_insert_with(tokio::time::Instant::now)
        .elapsed()
        < SESSION_HOST_IDLE_TTL
    {
        return Ok(false);
    }
    // A parent mirror can miss a child's completion. Only the current child
    // ledgers may veto shutdown, not a stale in-memory Running snapshot.
    if !local_subagents_are_idle(store, session_id).await?
        || !session_host_is_idle(&store.state(session_id).await?, false, false)
    {
        *idle_since = None;
        return Ok(false);
    }
    Ok(true)
}

fn local_owner_rejected_newer_schema(event: &SessionEvent) -> bool {
    let SessionEventKind::Error { message } = &event.kind else {
        return false;
    };
    if event.sequence != 0 {
        return false;
    }
    let Some(reason) = message.strip_prefix(
        "The active session owner is not accepting commands yet: session owner rejected command: ",
    ) else {
        return false;
    };
    ["workspace", "autonomy"].iter().any(|database| {
        let Some(versions) = reason.strip_prefix(&format!("{database} database schema version ")) else {
            return false;
        };
        let Some((actual, expected)) = versions.split_once(" was written by a newer Borg; expected ") else {
            return false;
        };
        matches!((actual.parse::<u64>(), expected.parse::<u64>()), (Ok(actual), Ok(expected)) if actual > expected)
    })
}

/// A stopped state is the durable result of the previous local process going
/// away, not the state of the new process the user just asked to resume. Keep
/// the owner UI responsive while the actor rehydrates a long session; the
/// actor's first real status event will replace this presentation state.
fn resume_display_state(
    mut state: SessionState,
    access: LocalSessionAccess,
    resuming: bool,
) -> SessionState {
    if resuming
        && access == LocalSessionAccess::Owned
        && state.status == Some(SessionStatus::Stopped)
    {
        state.status = Some(SessionStatus::Ready);
        state.status_detail = None;
    }
    state
}

fn owner_shutdown_should_handoff_to_viewer(
    access: LocalSessionAccess,
    status: SessionStatus,
    prompt_submission_pending: bool,
    subagents_working: bool,
    control_server: Option<&LocalSessionControlServer>,
) -> bool {
    access == LocalSessionAccess::Owned
        && (prompt_submission_pending
            || subagents_working
            || matches!(
                status,
                SessionStatus::Starting
                    | SessionStatus::Running
                    | SessionStatus::WaitingForApproval
            ))
        && control_server.is_some_and(LocalSessionControlServer::has_attached_viewers)
}

fn local_prompt_submission_pending(
    pending_prompt_ids: &HashSet<Uuid>,
    local_prompt_admissions: &Mutex<HashSet<Uuid>>,
) -> bool {
    !pending_prompt_ids.is_empty()
        || !local_prompt_admissions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty()
}

async fn stop_stale_local_owner_and_acquire(
    lock_path: &Path,
    control_socket_path: &Path,
    session_id: Uuid,
) -> Result<SessionWriterLease> {
    // A crashed owner releases the OS file lock even if its control socket and
    // owner metadata remain on disk. Prefer the lock as the source of truth so
    // a stale socket cannot make resume fail before the new actor starts.
    if let Some(writer) = SessionWriterLease::try_acquire(lock_path)? {
        return Ok(writer);
    }
    let sessions_dir = lock_path.parent().unwrap_or_else(|| Path::new("."));
    anyhow::ensure!(
        obsolete_local_session_owner_pid(sessions_dir, session_id, lock_path)?.is_some(),
        "session owner is not verified obsolete; refusing to interrupt it"
    );
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    if let Err(error) = send_local_session_command(
        control_socket_path,
        session_id,
        HostCommand::Stop { session_id },
    )
    .await
    {
        let control_endpoint_gone =
            error
                .root_cause()
                .downcast_ref::<io::Error>()
                .is_some_and(|error| {
                    matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    )
                });
        let safely_obsolete =
            obsolete_local_session_owner_pid(sessions_dir, session_id, lock_path)?.is_some();
        if !control_endpoint_gone && !safely_obsolete {
            return Err(error).context("failed to ask the obsolete local session owner to stop");
        }
        if safely_obsolete {
            tracing::warn!(
                session_id = %session_id,
                "obsolete local session owner did not accept the graceful stop command; will escalate after the handoff grace period"
            );
        }
        // The owner can close or remove its control socket just before its
        // process releases the writer lease. Keep polling the authoritative lock
        // instead of turning that handoff race into a failed resume.
    }
    loop {
        if let Some(writer) = SessionWriterLease::try_acquire(lock_path)? {
            return Ok(writer);
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    if let Some(pid) = obsolete_local_session_owner_pid(sessions_dir, session_id, lock_path)? {
        tracing::warn!(
            session_id = %session_id,
            pid,
            "force-terminating the verified obsolete local session owner"
        );
        force_terminate_obsolete_local_session_owner(sessions_dir, session_id, lock_path)?;
        let force_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if let Some(writer) = SessionWriterLease::try_acquire(lock_path)? {
                return Ok(writer);
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < force_deadline,
                "verified obsolete local session owner did not release its writer lease after termination"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    anyhow::bail!("obsolete local session owner did not release its writer lease")
}

async fn run_local_agent_session(
    args: &LocalAgentCliArgs,
    selected_session: Option<Uuid>,
    restored_prompt: Option<(String, Vec<PathBuf>)>,
    session_root_override: Option<&Path>,
    crash_context: Arc<TuiCrashContext>,
    reusable_terminal: Option<BorgTerminal>,
    // A caller that already owns a journal passes it; everything else resolves
    // the configured one. Tests need this because a session root no longer
    // implies a store, so without it they would drive a different database
    // than the one they seeded.
    store_override: Option<Arc<dyn SessionStore>>,
) -> Result<Option<(Uuid, Option<(String, Vec<PathBuf>)>, Option<BorgTerminal>)>> {
    let startup_started = std::time::Instant::now();
    let mut agent_config = AgentConfig::load(args.config.as_deref())?;
    let _local_provider_env = agent_config.apply_local_provider_env();
    let agent_config_path = AgentConfig::path(args.config.as_deref());
    let mut agent_config_signature = agent_config_file_signature(agent_config_path.as_deref());
    let mut editor_preferences = EditorPreferences::load()?;
    let mut dictation_config = dictation_config_with_preferences(&editor_preferences);
    let host_config_path = default_host_config_path();
    let sessions_dir = session_root_override.map_or_else(
        || {
            host_config_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("sessions")
        },
        Path::to_path_buf,
    );
    let interactive_store_open = io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && !args.json
        && !args.print
        && !args.gui_owner
        && args.session_host.is_none()
        && !BorgTerminal::fallback_requested();
    if interactive_store_open {
        borg_tui::warm_syntax_highlighting();
    }
    let store_open_started = std::time::Instant::now();
    // The backend is chosen once, here, from BORG_SESSIONS_URL. The factory
    // resolves every satellite tier up front and fails if one is missing, so a
    // misconfigured backend is a startup error rather than a stall later on.
    let (durable_store, opened) = match store_override {
        Some(store) => (store, None),
        None => {
            let opened = borg_remote::session_store::factory::open(
                &borg_remote::session_store::factory::SessionStoreConfig::from_env(),
            )
            .await?;
            (Arc::clone(opened.session()), Some(opened))
        }
    };
    let store_open_ms = store_open_started.elapsed().as_millis() as u64;
    let session_id = if let Some(session_id) =
        selected_session.or(args.resume).or(args.session_host)
    {
        session_id_if_present(durable_store.as_ref(), session_id).await?
    } else if args.continue_latest {
        let current_dir = args
            .cwd
            .as_deref()
            .unwrap_or_else(|| Path::new("."))
            .canonicalize()
            .context("current project directory does not exist")?;
        latest_session_id_in_directory(&sessions_dir, durable_store.as_ref(), &current_dir)
            .await?
            .context("there are no non-empty local Borg sessions to continue in this directory")?
    } else {
        Uuid::new_v4()
    };
    crash_context.set_session_id(session_id);
    let lock_path = sessions_dir.join(format!("{session_id}.lock"));
    let control_socket_path = session_control_socket_path(&sessions_dir, session_id);
    let remote_launch_present = owned_by_remote_host(durable_store.as_ref(), session_id).await?;
    let writer = SessionWriterLease::try_acquire(&lock_path)?;
    let session_access = if writer.is_some() {
        LocalSessionAccess::Owned
    } else {
        LocalSessionAccess::Attached
    };
    // A competing launcher may have started the host while this process opened
    // the store. A host must never become a viewer or stop the winning owner.
    if args.session_host.is_some() && session_access.is_attached() {
        return Ok(None);
    }
    if !durable_store.contains_session(session_id).await? {
        anyhow::ensure!(
            !session_access.is_attached(),
            "local Borg session {session_id} has no durable state"
        );
        if let Some(workspace_id) = args.workspace {
            durable_store
                .create_session_in_workspace(session_id, workspace_id)
                .await?;
        } else {
            durable_store.create_session(session_id).await?;
        }
    }
    // Past the ownership race: this process is running, so prove every tier is
    // present before entering any loop that would otherwise retry a missing one
    // forever. A host that exited above never reaches here, and so never pays
    // to build tiers it would not have used.
    let resolve_started = std::time::Instant::now();
    let resolved = match opened {
        Some(opened) => opened.resolve().await?,
        None => {
            borg_remote::session_store::factory::resolve_tiers(Arc::clone(&durable_store)).await?
        }
    };
    let store: Arc<dyn SessionStore> = Arc::clone(resolved.session());
    if session_access == LocalSessionAccess::Owned
        && let Some(authority) = store.postgres_authority()
    {
        borg_remote::session_store::postgres::storage::spawn_storage_maintenance(authority.pool);
    }
    let resolve_ms = resolve_started.elapsed().as_millis() as u64;
    let state_started = std::time::Instant::now();
    let mut session_state = store.state(session_id).await?;
    let suppress_terminal_live_tail = interactive_store_open
        && matches!(
            session_state.status,
            Some(
                SessionStatus::Ready
                    | SessionStatus::Completed
                    | SessionStatus::Failed
                    | SessionStatus::Stopped
            )
        );
    // Context usage is intentionally coalesced live state rather than a
    // durable transcript event. Resume must seed the footer from that latest
    // snapshot too; otherwise every long session briefly (or permanently,
    // until the next provider event) advertises the misleading 100% headroom.
    let live_state_events = store.live_events_after(session_id, 0).await?;
    let state_ms = state_started.elapsed().as_millis() as u64;
    for live in &live_state_events {
        if let SessionEventKind::ContextWindowUpdated {
            context_tokens,
            context_window_tokens,
        } = &live.event.kind
        {
            session_state.usage.context_tokens = Some(*context_tokens);
            session_state.usage.context_window_tokens = Some(*context_window_tokens);
        }
    }
    let mut stale_local_owner = session_access.is_attached()
        && !remote_launch_present
        && local_session_owner_is_active(&sessions_dir, session_id)?
        && !local_session_owner_uses_current_binary(&sessions_dir, session_id)?;
    let resuming = session_state.latest_sequence > 0;
    let mut current_goal = session_state.goal.clone();
    let mut current_todos = session_state.todos.clone();
    let mut session_usage = SessionUsage::from_projection(&session_state.usage);
    let recorded_config = session_state.configuration.as_ref().map(|configuration| {
        (
            configuration.cwd.clone(),
            configuration.provider,
            configuration.model.clone(),
            configuration.effort.clone(),
            Some(configuration.fast),
            Some(configuration.ultrafast),
            configuration.response_language,
            configuration.permission_mode,
        )
    });
    let requested_cwd = match args.cwd.as_deref() {
        Some(path) => Some(
            path.canonicalize()
                .with_context(|| format!("project directory does not exist: {}", path.display()))?,
        ),
        None if recorded_config.is_some() => None,
        None => Some(
            Path::new(".")
                .canonicalize()
                .context("current project directory does not exist")?,
        ),
    };
    // Without an explicit choice, a fresh session starts on the model last
    // used, then on the fallback chain's first route, provided its
    // subscription is signed in (or the route opted into API billing).
    let route_ready = |route: &borg_remote::ModelRoute| {
        route.allow_api_billing
            || !matches!(
                route.provider,
                CodingProvider::Claude | CodingProvider::Codex
            )
            || borg_remote::provider_subscription_credentials_present(route.provider)
    };
    let chain_start = (!resuming && args.provider.is_none() && args.model.is_none())
        .then(|| {
            editor_preferences
                .interaction
                .last_model
                .clone()
                // Never pair a remembered model with a provider that does not
                // offer it; the next route or the provider default applies.
                .filter(|route| {
                    route.model.as_deref().is_none_or(|model| {
                        route
                            .provider
                            .model_catalog()
                            .is_none_or(|catalog| catalog.supports_model(model))
                    })
                })
                .filter(route_ready)
                .or_else(|| {
                    agent_config
                        .capabilities
                        .model_fallback
                        .first()
                        .cloned()
                        .filter(route_ready)
                })
        })
        .flatten();
    let requested_provider = if let Some(route) = &chain_start {
        route.provider
    } else if args
        .model
        .as_deref()
        .is_some_and(|model| agent_config.has_configured_model(model))
    {
        CodingProvider::OpenAiCompatible
    } else {
        args.provider().into()
    };
    // An interactive session opens sign-in itself (the credential pre-flight
    // below), so only a run with no terminal to sign in from stops here.
    if (args.print || args.json)
        && !resuming
        && chain_start.is_none()
        && args.provider.is_none()
        && matches!(
            requested_provider,
            CodingProvider::Claude | CodingProvider::Codex
        )
    {
        ensure!(
            crate::cli::default_subscription_ready(args.provider()),
            "automatic provider selection requires a subscription login; \
             sign in or pass --provider explicitly (no API-key billing was selected)"
        );
    }
    let codex_backup = automatic_codex_backup_profile(
        requested_provider,
        args.provider.is_some() || chain_start.is_some(),
    );
    let requested_model = args
        .model
        .clone()
        .or_else(|| chain_start.as_ref().and_then(|route| route.model.clone()))
        .or_else(|| codex_backup.map(|(model, _)| model.to_string()))
        .or_else(|| default_model_for_provider(requested_provider));
    let requested_effort = args
        .effort
        .clone()
        .or_else(|| chain_start.as_ref().and_then(|route| route.effort.clone()))
        .or_else(|| {
            codex_backup.map(|(_, effort)| effort.to_string()).or_else(
                || match requested_provider {
                    CodingProvider::Codex => {
                        Some(borg_provider::codex_default_effort().to_string())
                    }
                    // OpenRouter and the Vercel gateway both span reasoning and
                    // non-reasoning models. Only send the optional reasoning
                    // parameter after an explicit user selection.
                    CodingProvider::OpenRouter | CodingProvider::Vercel => None,
                    CodingProvider::OpenAiCompatible => None,
                    CodingProvider::Claude => {
                        Some(borg_provider::claude_default_effort().to_string())
                    }
                    CodingProvider::Gemini => {
                        Some(borg_provider::gemini_default_effort().to_string())
                    }
                    CodingProvider::OpenCode => None,
                    CodingProvider::Kimi | CodingProvider::Glm => {
                        Some(borg_provider::kimi_default_effort().to_string())
                    }
                    CodingProvider::Qwen => Some(borg_provider::qwen_default_effort().to_string()),
                    // Grok Build and Muse Code choose their own reasoning depth, and the
                    // Anthropic lane sends extended thinking only when asked for it.
                    CodingProvider::Anthropic | CodingProvider::Grok | CodingProvider::Muse => None,
                },
            )
        });
    let (
        recorded_cwd,
        mut provider,
        mut model,
        mut effort,
        fast,
        ultrafast,
        response_language,
        permission_mode,
    ) = if let Some(recorded_config) = recorded_config {
        recorded_config
    } else {
        (
            requested_cwd
                .clone()
                .context("new sessions require a project directory")?,
            requested_provider,
            requested_model,
            requested_effort,
            Some(args.fast),
            Some(args.ultrafast),
            ResponseLanguage::Auto,
            args.permission.into(),
        )
    };
    anyhow::ensure!(
        !fast.unwrap_or(false) || provider.supports_fast(),
        "--fast is not supported by the {provider:?} transport"
    );
    let cwd = requested_cwd.unwrap_or(recorded_cwd);
    anyhow::ensure!(
        cwd.is_dir(),
        "recorded project directory no longer exists: {}; pass --cwd to resume the session in its new location",
        cwd.display()
    );
    let local_server =
        if provider == CodingProvider::OpenAiCompatible && !session_access.is_attached() {
            let lease = local_server::ensure(&agent_config.local, &cwd, model.as_deref()).await?;
            if model.is_none()
                && let Some(lease) = lease.as_ref()
                && !lease.model().is_empty()
            {
                model = Some(lease.model().to_string());
            }
            lease
        } else {
            None
        };
    anyhow::ensure!(
        !provider.uses_native_harness() || model.is_some(),
        "{provider:?} requires --model or BORG_OPENAI_COMPATIBLE_MODEL"
    );
    let mut capabilities = borg_remote::SessionCapabilities::from(&agent_config.capabilities);
    capabilities.thread_titles = editor_preferences.interaction.thread_titles;
    capabilities.title_model = editor_preferences.interaction.title_model.clone();
    capabilities.title_gateway = agent_config.configured_model_gateways().remove(
        &borg_remote::HelperModel::parse(capabilities.title_model.as_deref().unwrap_or_default())
            .model,
    );
    let provider_probe_started = std::time::Instant::now();
    capabilities.provider_capabilities = probe_provider_admission_capabilities().await;
    let provider_probe_ms = provider_probe_started.elapsed().as_millis() as u64;
    let team_policy = agent_config.autonomous_team_policy(&capabilities, provider, session_id);
    if !resuming
        && args.effort.is_none()
        && let Some(policy) = &team_policy
        && let Some(director) = policy.topology.members.iter().find(|member| {
            member.participant_id == session_id && member.role == borg_remote::TeamRole::Director
        })
    {
        effort = director.profile.reasoning_effort.clone();
    }
    let mut current_model = model.clone();
    let mut current_effort = effort.clone();
    let mut current_fast = fast.unwrap_or(false);
    let mut current_ultrafast = ultrafast.unwrap_or(false);
    let mut current_response_language = response_language;
    let local_settings = agent_config.local_agent_settings()?;
    let extensions_started = std::time::Instant::now();
    let (mut extension_catalog, extension_servers, extension_workflows) =
        crate::extensions::discover(&cwd, &agent_config.capabilities, &agent_config.extensions)?;
    let extensions_ms = extensions_started.elapsed().as_millis() as u64;
    extension_catalog.apply_editor_customization(&mut editor_preferences, &mut agent_config)?;
    let extension_skill_roots = extension_catalog.active_skill_roots();
    let mut observed_extension_revision = extension_catalog.revision.clone();
    let mut last_blu_discovery_error: Option<String> = None;
    let local_executor = LocalAgentTurnExecutor::with_settings(local_settings)
        .with_external_mcp_servers({
            let mut servers = agent_config.external_mcp_servers();
            servers.extend(extension_servers);
            servers
        })
        .with_extension_skill_roots(extension_skill_roots)
        .with_extension_workflows(extension_workflows)
        .with_extension_api(extension_catalog.api_snapshot());
    #[cfg(feature = "profiling")]
    let local_executor = if !session_access.is_attached() {
        match borg_remote::RuntimeProfiler::start(&sessions_dir, session_id)? {
            Some(profiler) => local_executor.with_profiler(profiler),
            None => local_executor,
        }
    } else {
        local_executor
    };
    let live_extension_executor = local_executor.clone();
    let executor: Arc<dyn AgentTurnExecutor> = Arc::new(local_executor);
    let lifecycle_executor = Arc::clone(&executor);
    let mut rendered = HashMap::new();
    let stdin_is_terminal = io::stdin().is_terminal();
    let machine_output = args.json || args.print || args.gui_owner || args.session_host.is_some();
    let can_prompt = stdin_is_terminal && !machine_output;
    let rich_tui_allowed = rich_terminal_can_prompt(
        stdin_is_terminal,
        io::stdout().is_terminal(),
        machine_output,
    ) && !BorgTerminal::fallback_requested();
    if rich_tui_allowed {
        tokio::spawn(async {
            if let Err(error) = borg_provider::refresh_opencode_go_model_catalog().await {
                tracing::debug!(%error, "OpenCode Go model catalog unavailable");
            }
        });
        tokio::spawn(async {
            if let Err(error) = borg_provider::refresh_openrouter_model_catalog().await {
                tracing::debug!(%error, "OpenRouter model catalog unavailable; keeping current/manual model fallback");
            }
        });
        tokio::spawn(async {
            if let Err(error) = borg_provider::refresh_vercel_model_catalog().await {
                tracing::debug!(%error, "Vercel AI Gateway model catalog unavailable; keeping current/manual model fallback");
            }
        });
        // Per-vendor capabilities, including for the direct routes that have
        // no gateway catalog of their own. Absent or stale data only means the
        // effort picker stays closed for a model it cannot describe.
        tokio::spawn(async {
            borg_provider::models_catalog::ensure_loaded().await;
            tracing::debug!(
                loaded = borg_provider::models_catalog::loaded(),
                "models.dev catalog ready"
            );
        });
    }
    let fallback_terminal = can_prompt && !rich_tui_allowed;
    let mut initial_prompt = if !args.prompt.is_empty() {
        Some(args.prompt.join(" "))
    } else if !stdin_is_terminal && !args.gui_owner && args.session_host.is_none() {
        let mut piped = String::new();
        tokio::io::stdin().read_to_string(&mut piped).await?;
        (!piped.trim().is_empty()).then(|| piped.trim().to_string())
    } else {
        None
    };
    let initial_peers = if let Some(peer_arg) = args.peer_provider {
        let topic = initial_prompt
            .as_deref()
            .context("--peer-provider requires an initial prompt")?
            .to_string();
        let peer_provider: CodingProvider = peer_arg.into();
        let task_name = format!("peer_{}", provider_name(peer_provider).replace('-', "_"));
        initial_prompt = Some(format!(
            "{topic}\n\nYou are the lead participant in a mixed-provider Borg thread. \
             Your peer `{task_name}` is already working on the same problem. Use the \
             team messaging tools to exchange arguments and evidence, coordinate any \
             workspace edits, and synthesize a final answer that incorporates both \
             participants' work."
        ));
        vec![SpawnSubagent {
            desktop: false,
            task_name: task_name.clone(),
            message: format!(
                "{topic}\n\nYou are `{task_name}`, a peer participant in a mixed-provider \
                 Borg thread. Investigate independently, then use send_message or \
                 followup_task to discuss findings with `/root`. Coordinate before \
                 editing shared files and keep working until the lead can synthesize \
                 the joint result."
            ),
            provider: Some(peer_provider),
            model: args.peer_model.clone(),
            effort: args.peer_effort.clone(),
            fast: None,
            ultrafast: None,
        }]
    } else {
        Vec::new()
    };
    let has_initial_prompt = initial_prompt.is_some();
    let interactive = can_prompt || args.gui_owner || args.session_host.is_some();
    let history_started = std::time::Instant::now();
    let (mut history, mut history_page_before_sequence) = if args.session_host.is_some() {
        // The headless host has no transcript to render. Its actor restores the
        // recovery projection after publishing control; never replay the entire
        // journal here before a terminal can attach.
        (Vec::new(), session_state.latest_sequence.saturating_add(1))
    } else {
        let history = if can_prompt && !fallback_terminal {
            recent_tui_history(store.as_ref(), session_id, session_state.latest_sequence).await?
        } else {
            complete_tui_history(store.as_ref(), session_id, session_state.latest_sequence).await?
        };
        (history.events, history.page_before)
    };
    let history_ms = history_started.elapsed().as_millis() as u64;
    if can_prompt && !fallback_terminal {
        // Durable history is the transcript source of truth, while the latest
        // coalesced message/reasoning rows are the live tail of an in-flight
        // turn. Seed both in order so resume shows thinking immediately and
        // never treats the ephemeral snapshot as a second durable message.
        history.extend(
            live_state_events
                .into_iter()
                .map(|live| live.event)
                .filter(|event| {
                    !suppress_terminal_live_tail
                        && matches!(
                            event.kind,
                            SessionEventKind::Message { .. }
                                | SessionEventKind::ReasoningDelta { .. }
                        )
                }),
        );
    }
    let mut history_start_reached = history_page_before_sequence <= 1;
    let (team_history, tail_team_snapshots) = if can_prompt && !fallback_terminal {
        subagent_state_from_history(&history)
    } else {
        (Vec::new(), Vec::new())
    };
    // Views need the complete roster before replay; headless hosts need it
    // for idle/upgrade safety. Include the fork's takeover roster too.
    let roster_started = std::time::Instant::now();
    let team_snapshots =
        if resuming && ((can_prompt && !fallback_terminal) || args.session_host.is_some()) {
            let team = store
                .as_ref()
                .team_roster(session_id)
                .await
                .context("failed to restore the team roster before transcript replay")?;
            latest_subagent_snapshots(&team)
        } else {
            tail_team_snapshots
        };
    let roster_ms = roster_started.elapsed().as_millis() as u64;
    // The initial host prompt keeps its admission key across startup retries.
    let request_id = if args.session_host.is_some() {
        session_id
    } else {
        initial_prompt
            .as_ref()
            .map_or(session_id, |_| Uuid::new_v4())
    };
    let launch = LaunchSession {
        request_id,
        cwd: cwd.clone(),
        provider,
        model: model.clone(),
        effort: effort.clone(),
        fast,
        ultrafast,
        response_language,
        permission_mode,
        // The directory is a workspace label, not an explicit thread title.
        name: None,
        initial_prompt,
        capabilities,
        subagent_concurrency_limit: Some(agent_config.subagent_concurrency_limit()),
        // The local executor owns the live snapshot. Keeping launch roots
        // empty avoids pinning or duplicating the startup catalog forever.
        extension_skill_roots: Vec::new(),
        team_policy,
    };
    if session_access.is_attached() {
        if remote_launch_present {
            anyhow::bail!(
                "this session is still owned by the background Borg remote host; reopen it from the connected remote chat instead of starting a second local writer"
            );
        }
        #[cfg(unix)]
        tracing::info!(%session_id, "attaching to active local session owner");
        #[cfg(not(unix))]
        anyhow::bail!("cannot resume this session while its writer is active in another process");
    } else {
        tracing::info!(%session_id, "acquired local session ownership");
    }
    let (remote_command_tx, mut remote_commands) = mpsc::channel(64);
    let mut remote_open = !session_access.is_attached()
        && interactive
        && !args.local_only
        && !args.ephemeral
        && borg_remote::read_host_config(&host_config_path)
            .is_ok_and(|config| config.mirror_local_sessions);
    let mut mirror_shutdown = None;
    let mut mirror_task = None;
    let mut collab_child: Option<Child> = None;
    let mut collaboration_task: Option<tokio::task::JoinHandle<CollaborationTaskResult>> = None;
    if remote_open {
        let mut registration = launch.clone();
        // Attached-session identity is stable across CLI resume and does not
        // inherit the current turn's message/idempotency key.
        registration.request_id = session_id;
        registration.initial_prompt = None;
        let config_path = host_config_path.clone();
        let mirror_store = Arc::clone(&store);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        mirror_shutdown = Some(shutdown_tx);
        let command_tx = remote_command_tx.clone();
        mirror_task = Some(tokio::spawn(async move {
            if let Err(error) = mirror_local_session(
                &config_path,
                mirror_store,
                session_id,
                registration,
                command_tx,
                shutdown_rx,
            )
            .await
            {
                tracing::warn!(%error, "remote mirror stopped");
            }
        }));
    }
    if !args.json && fallback_terminal {
        println!(
            "\n  BORG  {} · {} · {}{}\n  session {}\n",
            provider_name(provider),
            cwd.display(),
            permission_name(permission_mode),
            if fallback_terminal {
                " · fallback terminal"
            } else {
                ""
            },
            session_id,
        );
        if remote_open {
            println!("  Remote mirror enabled (durable-store-first and offline-safe).");
        }
        if resuming {
            if !can_prompt || fallback_terminal {
                print_history(&history);
            }
            println!(
                "\n  {}. Type /help for controls.\n",
                if session_access.is_attached() {
                    "Attached to active session"
                } else {
                    "Resumed"
                }
            );
        } else if interactive && !has_initial_prompt {
            println!("  Type a request. /help shows controls.\n");
            if !provider_connection_ready(provider).await {
                println!(
                    "  {} is not connected yet: {}\n",
                    provider.label(),
                    credential_guidance(provider)
                );
            }
        } else if interactive {
            println!("  Running the initial turn. Type to steer or queue.\n");
        } else {
            println!("  Running one turn.\n");
        }
    }

    let (session_command_tx, session_commands) = mpsc::channel(64);
    let (interrupt_tx, interrupt_commands) = mpsc::channel(1);
    let interrupt = SessionInterrupt::default();
    let mut interrupt_acknowledged = interrupt.subscribe();
    // The owned actor is the single ordered live source. A generous bounded
    // queue absorbs bursty child/tool traffic while preserving backpressure;
    // do not merge the same actor stream back through the store here, because a
    // durable boundary can delete its preceding live row before that second
    // reader observes it and permanently desynchronise the owner UI.
    let (session_event_tx, mut session_events) = mpsc::channel(4_096);
    let local_prompt_admissions = Arc::new(Mutex::new(HashSet::new()));
    let actor_lock_path = lock_path.clone();
    let registration_template = launch.clone();
    let control_server = if session_access.is_attached() {
        None
    } else {
        Some(LocalSessionControlServer::start_with_priority_commands(
            control_socket_path.clone(),
            session_id,
            writer.as_ref().expect("session owner holds writer lease"),
            session_command_tx.clone(),
            interrupt_tx.clone(),
            interrupt.clone(),
            Some(Arc::clone(&local_prompt_admissions)),
            Arc::clone(&store),
        )?)
    };
    if let Some(server) = control_server.as_ref() {
        server.seed_durable_watermark(session_state.latest_sequence);
    }
    if args.session_host.is_some() {
        // A resuming terminal waits for exactly this moment; every phase
        // before it is time the user stares at a blank screen.
        tracing::info!(
            %session_id,
            store_open_ms,
            resolve_ms,
            state_ms,
            provider_probe_ms,
            extensions_ms,
            history_ms,
            roster_ms,
            control_ms = store_open_started.elapsed().as_millis() as u64,
            "session host published control"
        );
    }
    let actor = if session_access.is_attached() {
        tokio::spawn(run_attached_session(
            Arc::clone(&store),
            session_id,
            actor_lock_path,
            control_socket_path.clone(),
            session_state.latest_sequence,
            session_commands,
            session_event_tx,
        ))
    } else {
        let writer = writer.expect("session owner holds writer lease");
        let actor_interrupt = interrupt.clone();
        let actor_store = Arc::clone(&durable_store);
        let actor_session_root = sessions_dir.clone();
        tokio::spawn(async move {
            run_agent_session_with_priority_commands(
                &actor_session_root,
                session_id,
                launch,
                session_commands,
                interrupt_commands,
                actor_interrupt,
                session_event_tx,
                executor,
                actor_store,
                writer,
                initial_peers,
            )
            .await
        })
    };
    let (ui_interaction_tx, mut ui_interaction_completions, ui_interaction_task) =
        spawn_ui_interaction_dispatcher(Arc::clone(&store), session_command_tx.clone());
    let (editor_preferences_tx, mut editor_preferences_errors, editor_preferences_task) =
        spawn_editor_preferences_writer(editor_preferences.clone());
    let (payload_hydration_tx, mut payload_hydration_results, payload_hydration_task) =
        spawn_payload_hydrator(Arc::clone(&store));
    let (terminal_io_tx, mut terminal_io_completions) = spawn_terminal_io_worker();
    let mut shutdown_signals =
        ShutdownSignals::new().context("failed to install process shutdown handlers")?;
    let mut terminal = if rich_tui_allowed {
        if let Some(mut terminal) = reusable_terminal {
            terminal.retarget(
                &sessions_dir,
                session_id,
                cwd.clone(),
                &agent_config.keybindings,
            )?;
            terminal.set_configured_model_entries(agent_config.configured_model_entries());
            terminal.set_commit_model_gateways(agent_config.configured_model_gateways());
            terminal.set_custom_providers(agent_config.providers.clone());
            terminal.set_model_fallback(agent_config.models.specs(), agent_config.models.is_flat());
            terminal.set_extension_commands(extension_catalog.api_snapshot().commands);
            Some(terminal)
        } else {
            match BorgTerminal::enter(
                &sessions_dir,
                session_id,
                cwd.clone(),
                &agent_config.keybindings,
            ) {
                Ok(terminal) => Some(terminal),
                Err(error) => {
                    eprintln!("  Rich terminal unavailable ({error}); using line input.");
                    if resuming {
                        print_history(&history);
                    }
                    None
                }
            }
        }
    } else {
        None
    };
    let mut last_attached_focus_ping: Option<std::time::Instant> = None;
    if let Some(terminal) = terminal.as_mut() {
        terminal.set_pinned_models(editor_preferences.models.pinned.clone());
        if let Some(server) = control_server.as_ref() {
            server.record_human_focus();
        } else {
            last_attached_focus_ping = Some(std::time::Instant::now());
            let focus_socket = control_socket_path.clone();
            tokio::spawn(async move {
                record_local_session_focus(&focus_socket).await;
            });
        }
    }
    crash_context
        .tui_active
        .store(terminal.is_some(), Ordering::Release);
    let startup_update_notice = crate::updater::manual_update_notice();
    let retry_notice = crash_context.take_retry_notice();
    let display_session_state =
        resume_display_state(session_state.clone(), session_access, resuming);
    let mut antigravity_preflight = None;
    if let Some(terminal) = terminal.as_mut() {
        // This session's actor and tools run on this machine, so the paths
        // its messages link name files here.
        terminal.set_local_file_links(true);
        terminal.set_configured_model_entries(agent_config.configured_model_entries());
        terminal.set_commit_model_gateways(agent_config.configured_model_gateways());
        terminal.set_custom_providers(agent_config.providers.clone());
        terminal.set_extension_commands(extension_catalog.api_snapshot().commands);
        let seed_started = std::time::Instant::now();
        terminal.seed_team_roster(&team_snapshots);
        terminal.seed_history(&history);
        terminal.seed_session_state(&display_session_state);
        // Bring back whatever the composer was holding when this session was
        // last closed. A fresh session has no sidecar, so this is a no-op there.
        terminal.restore_composer_draft();
        let seed_ms = seed_started.elapsed().as_millis() as u64;
        if let Some(notice) = startup_update_notice.as_deref() {
            terminal.set_notice(notice);
        } else if let Some(notice) = retry_notice.as_deref() {
            terminal.set_notice(notice);
        } else if stale_local_owner {
            terminal.set_notice(
                "Older Borg worker · upgrades automatically when this turn and all active subagents are idle"
                    .to_string(),
            );
        } else if extension_catalog.has_errors() {
            terminal.set_notice(format!(
                "Blu isolated {} invalid extension{} · run `borg extensions doctor`",
                extension_catalog.error_count(),
                if extension_catalog.error_count() == 1 {
                    ""
                } else {
                    "s"
                },
            ));
        }
        let icon = icon_style_for_preference(editor_preferences.presentation.icons);
        terminal.set_icon_style(icon);
        // The mic icon is now chosen inside the enable-dictation flow rather
        // than in a picker forced open on first boot.
        terminal.set_dictation_settings(
            editor_preferences.interaction.dictation_enabled,
            editor_preferences.presentation.dictation_model.clone(),
        );
        terminal.set_diff_expansion(editor_preferences.presentation.effective_diff_expansion());
        terminal.set_auto_expand_tools(editor_preferences.presentation.auto_expand_tools);
        terminal.set_auto_expand_thinking(editor_preferences.presentation.auto_expand_thinking);
        terminal.set_tool_click_behavior(editor_preferences.presentation.tool_click_behavior);
        terminal.set_response_streaming(editor_preferences.presentation.response_streaming);
        terminal.set_action_descriptors(editor_preferences.presentation.action_descriptors);
        terminal.set_running_sweeps(editor_preferences.presentation.running_sweeps);
        terminal.set_composer_cursor_style(editor_preferences.presentation.composer_cursor_style);
        terminal.set_wrap_action_rows(editor_preferences.presentation.wrap_action_rows);
        terminal.set_show_action_done_at(editor_preferences.presentation.show_action_done_at);
        terminal.set_ui_language(editor_preferences.presentation.ui_language);
        terminal.set_layout_preferences(&editor_preferences.layout);
        terminal.set_capture_preferences(&editor_preferences.capture);
        terminal.set_helper_preferences(&editor_preferences.interaction);
        terminal.set_streaming_refresh_rate(u64::from(
            editor_preferences.presentation.streaming_refresh_rate_fps,
        ));
        terminal.set_completion_alerts(
            editor_preferences.interaction.completion_notifications,
            editor_preferences.interaction.completion_sound,
        );
        terminal.set_auto_copy_selection(editor_preferences.interaction.auto_copy_selection);
        terminal.set_key_hints(editor_preferences.interaction.key_hints);
        terminal.set_transcript_labels(
            editor_preferences.transcript.user_label.clone(),
            editor_preferences.transcript.assistant_label.clone(),
        );
        terminal.set_transcript_colors(&editor_preferences.transcript);
        if let Some((text, attachments)) = restored_prompt {
            // The sidecar or reused terminal may already hold this same draft.
            // Appending it again would duplicate unsent text during handoff.
            let already_restored = terminal
                .composer_draft()
                .is_some_and(|(draft, files)| draft == text && files == attachments);
            if !already_restored {
                terminal.restore_composer(text, attachments);
            }
        }
        // Credential pre-flight: a fresh session on a provider with no usable
        // credential must offer the sign-in flow now, not fail the first turn
        // with a raw provider error.
        let configured_route = model
            .as_deref()
            .is_some_and(|model| agent_config.has_configured_model(model));
        // A terminal attached to a fresh detached host sees the host's
        // configuration events, so "fresh" means no conversation yet.
        let conversation_started = resuming
            && (!history_start_reached
                || history
                    .iter()
                    .any(|event| matches!(event.kind, SessionEventKind::Message { .. })));
        let needs_credential_preflight =
            !conversation_started && !has_initial_prompt && !configured_route;
        let credential_preflight_shown =
            if needs_credential_preflight && provider == CodingProvider::Gemini {
                // Networked agy sign-in discovery must not hold the first frame.
                antigravity_preflight = Some(tokio::spawn(provider_connection_ready(provider)));
                false
            } else {
                needs_credential_preflight && !provider_connection_ready(provider).await
            };
        let nothing_connected = args.provider.is_none()
            && args.model.is_none()
            && !CodingProvider::ALL
                .into_iter()
                .any(provider_credentials_present);
        if credential_preflight_shown {
            if nothing_connected {
                terminal.welcome_sign_in();
            } else if provider_lane(provider).is_some() {
                let model = model.clone().or_else(|| {
                    provider
                        .model_catalog()
                        .map(|catalog| catalog.default_model.to_string())
                });
                terminal.connect_provider(provider, model);
            } else {
                terminal.set_notice(format!(
                    "{} is not connected yet · {}",
                    provider.label(),
                    credential_guidance(provider)
                ));
            }
        } else if !conversation_started && !has_initial_prompt && model.is_none() {
            // A connected provider without a default model, such as OpenCode.
            terminal.open_model_picker();
        }
        // First boot: emit one notification so the host terminal asks the OS
        // for notification permission (the popup a bare CLI cannot raise
        // itself). Do it once, only when notifications are not turned off, and
        // only when no more important startup notice is showing.
        if editor_preferences.interaction.completion_notifications != CompletionAlertPolicy::Off {
            let marker = notification_prime_marker();
            if !marker.exists() && terminal.prime_desktop_notification() {
                if let Some(parent) = marker.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::write(&marker, b"1\n");
                let startup_notice_shown = startup_update_notice.is_some()
                    || retry_notice.is_some()
                    || stale_local_owner
                    || extension_catalog.has_errors()
                    || credential_preflight_shown;
                if !startup_notice_shown {
                    terminal.set_notice(
                        "If your OS asks, allow notifications for this terminal so Borg can alert you when a turn finishes.".to_string(),
                    );
                }
            }
        }
        let draw_started = std::time::Instant::now();
        terminal.draw()?;
        let draw_ms = draw_started.elapsed().as_millis() as u64;
        tracing::info!(
            %session_id,
            store_open_ms,
            state_ms,
            provider_probe_ms,
            history_ms,
            roster_ms,
            seed_ms,
            draw_ms,
            first_paint_ms = startup_started.elapsed().as_millis() as u64,
            bootstrap_events = history.len(),
            "interactive session reached first paint"
        );
    } else if let Some(notice) = startup_update_notice.as_deref() {
        eprintln!("\n  {notice}\n");
    } else if let Some(notice) = retry_notice.as_deref() {
        eprintln!("\n  {notice}\n");
    }
    let mut displayed_update_notice = startup_update_notice;
    // Pending prompts are durable queue state, not part of the bounded
    // transcript bootstrap. Hydrate them after first paint so a long queue
    // cannot make resume wait on the full recovery projection, and ask the
    // store for the queue slice alone: the context slice carries every tool
    // payload in the session and is only needed by the agent actor's own
    // replay, not by the composer.
    let mut pending_prompt_task = (resuming && terminal.is_some()).then(|| {
        let pending_store = Arc::clone(&store);
        tokio::spawn(async move {
            pending_store
                .recovery_parts(session_id, RecoveryParts::QUEUE)
                .await
                .map(|recovery| recovery.queue_events)
        })
    });
    // Prompt recall is not part of first paint. The bounded transcript tail
    // already seeds the composer with the newest prompts; older prompts are
    // only needed when the user presses Up. Loading them here used to scan the
    // entire session event table before the first frame, which made long chats
    // feel like they were eagerly replaying their whole history.
    let mut composer_history_task = (resuming && terminal.is_some()).then(|| {
        let composer_store = Arc::clone(&store);
        tokio::spawn(async move {
            composer_store
                .recent_user_messages(session_id, RICH_TUI_PROMPT_HISTORY_LIMIT)
                .await
        })
    });
    // Team recovery reads the roster slice plus one bounded child-tail query
    // per roster entry. Start it only after the latest root tail is on screen
    // so it can never delay the first frame.
    let mut team_state_task = (resuming && terminal.is_some()).then(|| {
        let team_store = Arc::clone(&store);
        let team_sessions_dir = sessions_dir.clone();
        tokio::spawn(async move {
            load_subagent_thread_state(team_store.as_ref(), &team_sessions_dir, session_id).await
        })
    });
    if team_state_task.is_none()
        && let Some(terminal) = terminal.as_mut()
    {
        terminal.finish_child_history_hydration();
    }
    // Warm one bounded older page immediately after first paint. Upward
    // navigation then reveals already-loaded rows instead of waiting behind
    // unrelated session/team hydration work.
    let mut child_history_tasks: tokio::task::JoinSet<(Uuid, Result<Vec<SessionEvent>>)> =
        tokio::task::JoinSet::new();
    let mut child_page_task: Option<tokio::task::JoinHandle<(Uuid, Result<Vec<SessionEvent>>)>> =
        None;
    let mut history_page_task: Option<tokio::task::JoinHandle<Result<Vec<SessionEvent>>>> =
        (resuming && terminal.is_some() && !history_start_reached).then(|| {
            let before = history_page_before_sequence;
            let history_store = Arc::clone(&store);
            tokio::spawn(async move {
                older_tui_history(history_store.as_ref(), session_id, before).await
            })
        });
    let mut input = (can_prompt && terminal.is_none()).then(spawn_terminal_input);
    let mut input_open = can_prompt && terminal.is_none();
    let mut delivered_projection = DeliveredSessionProjection::new(display_session_state.clone());
    let mut status = display_session_state
        .status
        .unwrap_or(SessionStatus::Starting);
    let mut pending_approval = display_session_state.pending_approval_id.clone();
    let mut pending_provider_interaction = display_session_state
        .pending_provider_interaction_id
        .clone()
        .zip(
            display_session_state
                .pending_provider_interaction_kind
                .clone(),
        )
        .zip(
            display_session_state
                .pending_provider_interaction_payload
                .clone(),
        )
        .map(|((interaction_id, kind), payload)| (interaction_id, kind, payload));
    let mut child_pending_approvals = child_pending_approval_ids(&team_history);
    let mut working_subagents = working_subagent_ids(&team_snapshots);
    let mut saw_running = false;
    // A prompt can be accepted by the local command channel while the actor
    // still reports Ready. Preserve that handoff on terminal hangup instead
    // of mistaking the short admission window for an idle session.
    let mut pending_prompt_ids = HashSet::new();
    let mut prompt_timing: Option<PromptTiming> = None;
    let mut stop_sent = false;
    let mut user_requested_exit = false;
    let mut exit_notice = None;
    let mut detached_from_terminal = false;
    let mut detached_prompt = None;
    let mut handoff_on_safe_boundary = false;
    let mut session_host_idle_since = None;
    let mut last_ctrl_c = None;
    let mut terminal_dirty = false;
    let mut history_has_coalesced_events = history.iter().any(|event| event.sequence == 0);
    // Rebuilding from durable history while a coalesced live row is on screen
    // would roll that row back to its first-paint snapshot. Keep only the
    // sequence-zero live tail here rather than cloning the full durable
    // history on every turn; prepend durable `history` only on lazy page loads.
    let mut live_transcript_events: LiveEventQueue = history
        .iter()
        .filter(|event| event.sequence == 0)
        .cloned()
        .collect();
    let mut interaction_dirty = false;
    let mut streaming_frame_pending = false;
    let mut last_stream_text_at: Option<tokio::time::Instant> = None;
    let mut tool_started_frame_hold_until = None;
    let mut tui_fps = tui_refresh_rate(u64::from(editor_preferences.presentation.refresh_rate_fps));
    let mut tui_streaming_fps = tui_streaming_refresh_rate(u64::from(
        editor_preferences.presentation.streaming_refresh_rate_fps,
    ));
    let mut prevent_sleep = editor_preferences.interaction.prevent_sleep;
    let mut prevent_lid_sleep = editor_preferences.interaction.prevent_lid_sleep;
    let mut steer_active_turn =
        editor_preferences.interaction.active_messages == ActiveMessageBehavior::Steer;
    if let Some(terminal) = terminal.as_mut() {
        terminal.set_active_message_behavior(steer_active_turn);
        terminal.set_refresh_rate(tui_fps);
        terminal.set_prevent_sleep(prevent_sleep, prevent_lid_sleep);
    }
    let mut resume_session = None;
    let mut rewind_prompt = None;
    let mut pending_revert_sequence = None;
    let mut revert_fork_task: Option<RevertForkTask> = None;
    let mut sleep_inhibitor = SleepInhibitor::new(prevent_sleep, prevent_lid_sleep);
    let mut lid_sleep_auth_task: Option<tokio::task::JoinHandle<Result<(), String>>> = None;
    let mut dictation_recorder: Option<LocalDictationRecorder> = None;
    let mut dictation_task: Option<tokio::task::JoinHandle<Result<String>>> = None;
    let mut dictation_setup_task: Option<tokio::task::JoinHandle<Result<LocalDictationBackend>>> =
        None;
    let mut dictation_start_task: Option<DictationStartTask> = None;
    let mut usage_summary_task: Option<tokio::task::JoinHandle<String>> = None;
    let mut banked_reset_task: Option<tokio::task::JoinHandle<BankedResetTaskOutcome>> = None;
    let mut pending_banked_reset: Option<PendingBankedReset> = None;
    let mut subscription_login: Option<SubscriptionLogin> = None;
    let mut subscription_login_output: Option<mpsc::UnboundedReceiver<String>> = None;
    let mut resume_lookup_task: Option<tokio::task::JoinHandle<ResumeLookupResult>> = None;
    let mut dictation_backend: Option<LocalDictationBackend> = None;
    sleep_inhibitor.set_turn_active(matches!(
        status,
        SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingForApproval
    ));
    // A resumed session can attach to children that are already running.
    sleep_inhibitor.set_children_active(!working_subagents.is_empty());
    let mut render_frame_interval = tui_frame_interval(tui_fps);
    let mut render_tick = tui_render_interval(render_frame_interval);
    let mut interaction_tick = tui_render_interval(tui_frame_interval(tui_fps));
    let mut tui_timing = TuiTiming {
        session_id,
        ..TuiTiming::default()
    };
    let mut activity_tick = tokio::time::interval(ACTIVITY_FRAME_INTERVAL);
    activity_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut tool_timer_tick = tokio::time::interval(std::time::Duration::from_millis(100));
    tool_timer_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut idle_tick = tokio::time::interval(IDLE_FRAME_INTERVAL);
    idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut cache_tick = tokio::time::interval(std::time::Duration::from_secs(30));
    cache_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut agent_config_tick = tokio::time::interval(std::time::Duration::from_millis(500));
    agent_config_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut blu_tick = tokio::time::interval(EXTENSION_DISCOVERY_INTERVAL);
    blu_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut update_tick = tokio::time::interval(std::time::Duration::from_secs(1));
    update_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut session_host_tick = tokio::time::interval(std::time::Duration::from_secs(1));
    session_host_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut blu_discovery_task: Option<BluDiscoveryTask> = None;
    let mut agent_config_poll_task: Option<tokio::task::JoinHandle<AgentConfigPollResult>> = None;
    let mut child_status_tick = tokio::time::interval(std::time::Duration::from_secs(5));
    child_status_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut child_status_sync_task: Option<tokio::task::JoinHandle<Vec<SubagentSnapshot>>> = None;
    let mut shutdown_signal_open = true;
    let mut session_event_stream_open = true;
    let mut queued_session_events = LiveEventQueue::default();
    let mut projection_gap_repair_task: Option<ProjectionGapRepairTask> = None;
    let mut projection_tail_repair_task: Option<ProjectionGapRepairTask> = None;
    let mut projection_tail_tick = tokio::time::interval(std::time::Duration::from_millis(500));
    projection_tail_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stale_owner_handoff_task: Option<StaleOwnerHandoffTask> = if stale_local_owner
        && stale_local_owner_can_handoff(&session_state, !working_subagents.is_empty())
    {
        let lock_path = lock_path.clone();
        let socket_path = control_socket_path.clone();
        let store = Arc::clone(&store);
        Some(tokio::spawn(async move {
            // Prompt admission precedes the durable Starting event. Recheck
            // after a scheduling window without delaying the first frame.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if stale_local_owner_can_handoff(&store.state(session_id).await?, false)
                && local_subagents_are_idle(store.as_ref(), session_id).await?
            {
                let _writer =
                    stop_stale_local_owner_and_acquire(&lock_path, &socket_path, session_id)
                        .await?;
                return Ok(true);
            }
            Ok(false)
        }))
    } else {
        None
    };
    let mut ui_interaction_completions_open = true;
    let mut editor_preferences_errors_open = true;
    let mut payload_hydration_results_open = true;
    let mut terminal_io_completions_open = true;
    let mut import_task: Option<
        tokio::task::JoinHandle<Result<crate::importer::ImportTaskResult>>,
    > = None;
    let mut pending_import: Option<crate::importer::PreparedImport> = None;
    // Lid-closed wakefulness is on by default but needs root on macOS. Ask for
    // the one-time authorization at launch; a refusal is remembered so this
    // never turns into a nag.
    if prevent_sleep && prevent_lid_sleep {
        match (
            editor_preferences.interaction.lid_sleep_setup,
            sleep_inhibitor.lid_status(),
        ) {
            (LidSleepSetup::Ask, LidSleepStatus::NeedsAuthorization) => {
                if let Some(terminal) = terminal.as_mut() {
                    terminal.open_lid_sleep_authorization_picker();
                    terminal_dirty = true;
                }
            }
            (
                LidSleepSetup::Ask | LidSleepSetup::Declined,
                LidSleepStatus::Ready | LidSleepStatus::OnBattery,
            ) => {
                // The rule is already present (e.g. installed by another Borg
                // checkout); record it so the prompt does not reappear.
                editor_preferences.interaction.lid_sleep_setup = LidSleepSetup::Authorized;
                dispatch_editor_preferences_save(&editor_preferences_tx, &editor_preferences);
            }
            _ => {}
        }
    }
    'session: loop {
        // Drain input before starting background transcript work. Keep cheap
        // interaction frames schedulable even while draining a large backlog.
        let input_pending = terminal
            .as_ref()
            .is_some_and(BorgTerminal::has_pending_input);
        tokio::select! {
                    result = async {
                        lid_sleep_auth_task
                            .as_mut()
                            .expect("lid sleep authorization branch is guarded")
                            .await
                    }, if lid_sleep_auth_task.is_some() => {
                        lid_sleep_auth_task = None;
                        let notice = match result {
                            Ok(Ok(())) => {
                                editor_preferences.interaction.lid_sleep_setup = LidSleepSetup::Authorized;
                                dispatch_editor_preferences_save(&editor_preferences_tx, &editor_preferences);
                                sleep_inhibitor.invalidate_lid_authorization();
                                sleep_setting_notice(prevent_sleep, prevent_lid_sleep, sleep_inhibitor.lid_status())
                            }
                            Ok(Err(error)) => format!("Lid-close sleep prevention not enabled: {error}"),
                            Err(error) => format!("Lid-close sleep authorization task failed: {error}"),
                        };
                        if let Some(terminal) = terminal.as_mut() {
                            terminal.set_notice(notice);
                        }
                        terminal_dirty = true;
                    }
                    result = async { import_task.as_mut().expect("guarded import task").await }, if import_task.is_some() => {
                        import_task = None;
                        if let Some(terminal) = terminal.as_mut() {
                            match result {
                                Ok(Ok(crate::importer::ImportTaskResult::Prepared(plan, threads, memory))) => {
                                    let (thread_count, memory_count) = plan.counts();
                                    terminal.open_import_preview(thread_count, memory_count, threads, memory, &plan.warnings);
                                    pending_import = Some(plan);
                                }
                                Ok(Ok(crate::importer::ImportTaskResult::Complete(report))) => terminal.show_info("Import complete", report.summary()),
                                Ok(Err(error)) => terminal.show_info("Import failed", format!("{error:#}")),
                                Err(error) => terminal.show_info("Import failed", error.to_string()),
                            }
                            terminal_dirty = true;
                        }
                    }
                    _ = session_host_tick.tick(), if args.session_host.is_some() && !stop_sent => {
                        if session_host_idle_timeout(
                            store.as_ref(),
                            session_id,
                            delivered_projection.state(),
                            local_prompt_submission_pending(&pending_prompt_ids, &local_prompt_admissions),
                            control_server.as_ref().is_none_or(|server| server.has_attached_viewers()),
                            &mut session_host_idle_since,
                        ).await? {
                            // Attachments and prompt admissions can arrive while the
                            // durable team check is awaiting the store.
                            if control_server.as_ref().is_none_or(|server| server.has_attached_viewers())
                                || local_prompt_submission_pending(&pending_prompt_ids, &local_prompt_admissions)
                            {
                                session_host_idle_since = None;
                                continue;
                            }
                            tracing::info!(%session_id, "detached session host reached its idle TTL");
                            stop_sent = true;
                            user_requested_exit = true;
                            dispatch_host_command_without_blocking(
                                &session_command_tx,
                                HostCommand::Stop { session_id },
                            );
                        }
                    }
                    completion = terminal_io_completions.recv(), if terminal_io_completions_open => {
                        match completion {
                            Some(completion) => {
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.apply_terminal_io_completion(completion);
                                    terminal_dirty = true;
                                }
                            }
                            None => terminal_io_completions_open = false,
                        }
                    }
                    result = async {
                        stale_owner_handoff_task
                            .as_mut()
                            .expect("stale owner handoff branch is guarded")
                            .await
                    }, if stale_owner_handoff_task.is_some() => {
                        stale_owner_handoff_task = None;
                        match result {
                            Ok(Ok(true)) => {
                                stale_local_owner = false;
                                resume_session = Some(session_id);
                            }
                            Ok(Ok(false)) => {}
                            Ok(Err(error)) => {
                                tracing::warn!(%error, %session_id, "could not replace obsolete local session owner");
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.set_notice(format!(
                                        "Could not upgrade the older session owner: {error:#}"
                                    ));
                                    terminal_dirty = true;
                                }
                            }
                            Err(error) => {
                                tracing::warn!(%error, %session_id, "obsolete session owner handoff task failed");
                            }
                        }
                    }
                    // A bounded live send can miss the last durable row. With no
                    // successor there is no sequence gap to trigger the repair below.
                    // Read in a task so journal I/O cannot hold up Esc or painting.
                    _ = projection_tail_tick.tick(), if session_access == LocalSessionAccess::Owned
                        && session_event_stream_open
                        && projection_tail_repair_task.is_none()
                        && projection_gap_repair_task.is_none()
                        && queued_session_events.is_empty()
                        && session_events.is_empty() => {
                        let store = Arc::clone(&store);
                        let after = delivered_projection.state().latest_sequence;
                        projection_tail_repair_task = Some(tokio::spawn(async move {
                            store.events_after(session_id, after, 1_024).await
                        }));
                    }
                    result = async {
                        projection_tail_repair_task
                            .as_mut()
                            .expect("projection tail repair branch is guarded")
                            .await
                    }, if projection_tail_repair_task.is_some() => {
                        projection_tail_repair_task = None;
                        match result {
                            // Do not let a store snapshot overtake previews that
                            // arrived while the query was in flight. Retry when idle.
                            Ok(Ok(events)) if session_events.is_empty() && queued_session_events.is_empty() => {
                                queued_session_events.extend_front(events);
                            }
                            Ok(Ok(_)) => {}
                            Ok(Err(error)) => tracing::warn!(%error, %session_id, "session tail repair will retry"),
                            Err(error) => tracing::warn!(%error, %session_id, "session tail repair task will retry"),
                        }
                    }
                    result = async {
                        projection_gap_repair_task
                            .as_mut()
                            .expect("projection gap repair branch is guarded")
                            .await
                    }, if projection_gap_repair_task.is_some() => {
                        projection_gap_repair_task = None;
                        match result {
                            // Repairs fill a hole ahead of anything already pulled.
                            Ok(Ok(events)) => queued_session_events.extend_front(events),
                            Ok(Err(error)) => return Err(error),
                            Err(error) => {
                                return Err(anyhow::anyhow!("session projection repair task failed: {error}"));
                            }
                        }
                    }
                    result = async {
                        child_status_sync_task
                            .as_mut()
                            .expect("child status sync branch is guarded")
                            .await
                    }, if child_status_sync_task.is_some() => {
                        child_status_sync_task = None;
                        if let (Ok(agents), Some(terminal)) = (result, terminal.as_mut()) {
                            terminal_dirty |= terminal.sync_child_statuses(&agents);
                        }
                    }
                    _ = child_status_tick.tick(), if interactive && child_status_sync_task.is_none() => {
                        let mut agents = terminal
                            .as_ref()
                            .map(|terminal| terminal.team_roster_snapshots())
                            .unwrap_or_default();
                        if !agents.is_empty() {
                            let store = Arc::clone(&store);
                            let sessions_dir = sessions_dir.clone();
                            child_status_sync_task = Some(tokio::spawn(async move {
                                reconcile_subagent_snapshots(store.as_ref(), &sessions_dir, &mut agents).await;
                                agents
                            }));
                        }
                    }
                    result = async {
                        agent_config_poll_task
                            .as_mut()
                            .expect("agent config poll branch is guarded")
                            .await
                    }, if agent_config_poll_task.is_some() => {
                        agent_config_poll_task = None;
                        match result {
                            Ok((signature, Some(Ok(next)))) => {
                                let keybindings_changed = next.keybindings != agent_config.keybindings;
                                agent_config = next;
                                live_extension_executor.replace_configured_model_gateways(agent_config.configured_model_gateways());
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.set_configured_model_entries(
                                        agent_config.configured_model_entries(),
                                    );
                                    terminal.set_commit_model_gateways(agent_config.configured_model_gateways());
                                    terminal.set_custom_providers(agent_config.providers.clone());
                                    terminal.set_extension_commands(
                                        extension_catalog.api_snapshot().commands,
                                    );
                                }
                                observed_extension_revision.clear();
                                if let Some(task) = blu_discovery_task.take() {
                                    task.abort();
                                }
                                agent_config_signature = signature;
                                if let Some(terminal) = terminal.as_mut() {
                                    if keybindings_changed {
                                        if let Err(error) = terminal.reload_keybindings(&agent_config.keybindings) {
                                            terminal.set_notice(format!("Settings changed, but keybindings were invalid: {error:#}"));
                                        } else {
                                            terminal.set_notice("Agent settings reloaded · aliases/keybindings are live · Blu/MCP apply next turn".to_string());
                                        }
                                    } else {
                                        terminal.set_notice("Agent settings changed · endpoints and Blu/MCP apply next turn · other session policy applies next session".to_string());
                                    }
                                    terminal_dirty = true;
                                }
                            }
                            Ok((signature, Some(Err(error)))) => {
                                agent_config_signature = signature;
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.set_notice(format!("Agent settings not reloaded: {error}"));
                                    terminal_dirty = true;
                                }
                            }
                            Ok((_, None)) => {}
                            Err(error) => tracing::warn!(%error, "agent settings poll failed"),
                        }
                    }
                    result = async {
                        collaboration_task
                            .as_mut()
                            .expect("collaboration task branch is guarded")
                            .await
                    }, if collaboration_task.is_some() => {
                        collaboration_task = None;
                        if let Some(terminal) = terminal.as_mut() {
                            match result {
                                Ok(CollaborationTaskResult::Started { read_only, result }) => {
                                    match *result {
                                        Ok((child, view, control)) => {
                                            let notice = if read_only {
                                                format!("Read-only collaboration link:\n{view}")
                                            } else {
                                                format!("Control link:\n{control}\n\nRead-only link:\n{view}")
                                            };
                                            collab_child = Some(child);
                                            terminal.show_info("Collaboration", &notice);
                                        }
                                        Err(error) => {
                                            terminal.set_notice(format!("Collaboration failed: {error}"));
                                        }
                                    }
                                }
                                Ok(CollaborationTaskResult::Stopped) => {
                                    terminal.set_notice("Collaboration link stopped.".to_string());
                                }
                                Err(error) => {
                                    terminal.set_notice(format!("Collaboration task failed: {error}"));
                                }
                            }
                            terminal_dirty = true;
                        }
                    }
                    result = async {
                        resume_lookup_task
                            .as_mut()
                            .expect("resume lookup branch is guarded")
                            .await
                    }, if resume_lookup_task.is_some() => {
                        resume_lookup_task = None;
                        match result {
                            Ok(ResumeLookupResult::Options(Ok(sessions))) if sessions.is_empty() => {
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.set_notice(
                                        "No other saved Borg sessions. Use /resume <session-id>."
                                            .to_string(),
                                    );
                                }
                            }
                            Ok(ResumeLookupResult::Options(Ok(sessions))) => {
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.open_resume_picker(&sessions);
                                }
                            }
                            Ok(ResumeLookupResult::Directories(Ok(directories))) => {
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.open_directory_picker(&directories);
                                }
                            }
                            Ok(ResumeLookupResult::SwitchDirectory(Ok((target, directory)))) => {
                                let switched = session_access
                                    .switch(status, root_background_work_is_active(delivered_projection.state()) || !working_subagents.is_empty())
                                    .map_err(|error| error.to_string())
                                    .and_then(|switch| {
                                        // A fresh session (and its detached host) starts
                                        // in the viewer's directory.
                                        std::env::set_current_dir(&directory)
                                            .map_err(|error| format!("Cannot enter {}: {error}", directory.display()))?;
                                        Ok(switch)
                                    });
                                match switched {
                                    Ok(switch) => {
                                        tracing::info!(?switch, from = %session_id, to = %target, directory = %directory.display(), "switching directory");
                                        resume_session = Some(target);
                                        stop_sent = true;
                                        dispatch_host_command_without_blocking(
                                            &session_command_tx,
                                            HostCommand::Stop { session_id },
                                        );
                                    }
                                    Err(error) => {
                                        if let Some(terminal) = terminal.as_mut() {
                                            terminal.set_notice(error);
                                        }
                                    }
                                }
                            }
                            Ok(ResumeLookupResult::Switch(Ok(target))) => {
                                match session_access.switch(status, root_background_work_is_active(delivered_projection.state()) || !working_subagents.is_empty()) {
                                    Ok(switch) => {
                                        tracing::info!(?switch, from = %session_id, to = %target, "switching local session");
                                        resume_session = Some(target);
                                        stop_sent = true;
                                        dispatch_host_command_without_blocking(
                                            &session_command_tx,
                                            HostCommand::Stop { session_id },
                                        );
                                    }
                                    Err(error) => {
                                        if let Some(terminal) = terminal.as_mut() {
                                            terminal.set_notice(error.to_string());
                                        }
                                    }
                                }
                            }
                            Ok(ResumeLookupResult::Options(Err(error)))
                            | Ok(ResumeLookupResult::Switch(Err(error)))
                            | Ok(ResumeLookupResult::Directories(Err(error)))
                            | Ok(ResumeLookupResult::SwitchDirectory(Err(error))) => {
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.set_notice(error);
                                }
                            }
                            Err(error) => {
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.set_notice(format!("Session lookup failed: {error}"));
                                }
                            }
                        }
                        terminal_dirty = true;
                    }
                    Some(line) = async {
                        subscription_login_output
                            .as_mut()
                            .expect("subscription login output branch is guarded")
                            .recv()
                            .await
                    }, if subscription_login_output.is_some() => {
                        if let Some(terminal) = terminal.as_mut() {
                            if let Some(request) = terminal.subscription_sign_in_output(&line)
                                && !terminal_io_tx.send(request)
                            {
                                terminal.set_notice("Could not open the browser; use the link in the transcript.".to_string());
                            }
                            terminal_dirty = true;
                        }
                    }
                    result = async {
                        (&mut subscription_login
                            .as_mut()
                            .expect("subscription login branch is guarded")
                            .task)
                            .await
                    }, if subscription_login.is_some() => {
                        let login = subscription_login.take().expect("subscription login branch is guarded");
                        subscription_login_output = None;
                        let label = login.lane.label();
                        let outcome = result
                            .map_err(anyhow::Error::from)
                            .and_then(|outcome| outcome)
                            .and_then(|()| match &login.account {
                                Some(account) => Ok(format!("{label} login {account} connected and selected.")),
                                None => select_subscription_billing(lane_provider(login.lane)),
                            });
                        if outcome.is_ok() && login.account.is_none() {
                            // Drop any retained native subscription process so the
                            // next turn cannot use the old credential context.
                            lifecycle_executor.stop_session(session_id).await?;
                        }
                        if let Some(terminal) = terminal.as_mut() {
                            match &outcome {
                                Ok(message) => terminal.finish_subscription_sign_in(message.clone()),
                                Err(error) => terminal.finish_subscription_sign_in(format!(
                                    "{label} sign-in did not finish: {error:#}. The current login is unchanged."
                                )),
                            }
                            if outcome.is_ok() {
                                switch_to_pending_model(terminal, login.lane, session_id, provider, &ui_interaction_tx).await;
                            }
                            terminal_dirty = true;
                        }
                    }
                    result = async {
                        antigravity_preflight.as_mut().expect("preflight branch is guarded").await
                    }, if antigravity_preflight.is_some() => {
                        antigravity_preflight = None;
                        if matches!(result, Ok(false))
                            && provider == CodingProvider::Gemini
                            && pending_prompt_ids.is_empty()
                            && subscription_login.is_none()
                            && !matches!(status, SessionStatus::Running | SessionStatus::WaitingForApproval)
                            && let Some(terminal) = terminal.as_mut()
                        {
                            terminal.set_notice(format!("Antigravity sign-in could not be verified · {}", credential_guidance(provider)));
                            terminal_dirty = true;
                        }
                    }
                    result = async {
                        usage_summary_task
                            .as_mut()
                            .expect("usage summary branch is guarded")
                            .await
                    }, if usage_summary_task.is_some() => {
                        usage_summary_task = None;
                        if let Some(terminal) = terminal.as_mut() {
                            match result {
                                Ok(summary) => terminal.show_info("Usage", summary),
                                Err(error) => terminal.set_notice(format!("Usage lookup failed: {error}")),
                            }
                            terminal_dirty = true;
                        }
                    }
                    result = async {
                        banked_reset_task
                            .as_mut()
                            .expect("banked reset branch is guarded")
                            .await
                    }, if banked_reset_task.is_some() => {
                        banked_reset_task = None;
                        if let Some(terminal) = terminal.as_mut() {
                            match result {
                                Ok(BankedResetTaskOutcome::Prepared { pending, card, notice }) => {
                                    pending_banked_reset = pending;
                                    terminal.show_info("Banked resets", card);
                                    if let Some(notice) = notice {
                                        terminal.set_notice(notice);
                                    }
                                }
                                Ok(BankedResetTaskOutcome::Redeemed { notice, card }) => {
                                    pending_banked_reset = None;
                                    terminal.set_notice(notice);
                                    if let Some(card) = card {
                                        terminal.show_info("Banked reset", card);
                                    }
                                }
                                Err(error) => {
                                    terminal.set_notice(format!("Banked reset failed: {error}"));
                                }
                            }
                            terminal_dirty = true;
                        }
                    }
                    result = payload_hydration_results.recv(), if payload_hydration_results_open => {
                        match result {
                            Some(Ok(payloads)) => {
                                if let Some(terminal) = terminal.as_mut() {
                                    for (payload, bytes) in payloads {
                                        match terminal.hydrate_payload(&payload, bytes) {
                                            Ok(Some(request)) => {
                                                if !terminal_io_tx.send(request) {
                                                    terminal.set_notice(
                                                        "Could not access the clipboard".to_string(),
                                                    );
                                                }
                                            }
                                            Ok(None) => {}
                                            Err(error) => {
                                                terminal.set_notice(error.to_string());
                                                break;
                                            }
                                        }
                                    }
                                    terminal_dirty = true;
                                }
                            }
                            Some(Err(error)) => {
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.set_notice(error);
                                    terminal_dirty = true;
                                }
                            }
                            None => payload_hydration_results_open = false,
                        }
                    }
                    error = editor_preferences_errors.recv(), if editor_preferences_errors_open => {
                        match error {
                            Some(error) => {
                                tracing::warn!(%error);
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.set_notice(error);
                                    terminal_dirty = true;
                                }
                            }
                            None => editor_preferences_errors_open = false,
                        }
                    }
                    Ok(()) = interrupt_acknowledged.changed() => {
                        if let Some(terminal) = terminal.as_mut() {
                            terminal.acknowledge_interrupt();
                            terminal.draw_for_activity()?;
                            terminal_dirty = true;
                        }
                    }
                    completion = ui_interaction_completions.recv(), if ui_interaction_completions_open => {
                        let Some(completion) = completion else {
                            ui_interaction_completions_open = false;
                            continue;
                        };
                        match completion {
                            UiInteractionCompletion::Prompt {
                                submission,
                                outcome: UiPromptOutcome::Routed,
                            } => {
                                tracing::debug!(
                                    message_id = %submission.message_id,
                                    "durable UI prompt reached the session coordinator"
                                );
                                if let Some(timing) = prompt_timing
                                    .as_mut()
                                    .filter(|timing| timing.message_id == submission.message_id)
                                {
                                    timing.routed = Some(std::time::Instant::now());
                                }
                            }
                            UiInteractionCompletion::Prompt {
                                submission,
                                outcome: UiPromptOutcome::PersistenceFailed(error),
                            } => {
                                pending_prompt_ids.remove(&submission.message_id);
                                local_prompt_admissions
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                    .remove(&submission.message_id);
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.reject_optimistic_prompt(
                                        submission.target,
                                        submission.message_id,
                                        submission.rejected_text,
                                        submission.attachments,
                                    );
                                    terminal.set_notice(format!(
                                        "Could not durably {}: {error}",
                                        submission.kind.failure_label(),
                                    ));
                                    interaction_dirty = true;
                                    terminal_dirty = true;
                                }
                                if submission.started_idle_turn
                                    && pending_prompt_ids.is_empty()
                                    && status == SessionStatus::Starting
                                {
                                    status = SessionStatus::Ready;
                                    sleep_inhibitor.set_turn_active(false);
                                }
                            }
                            UiInteractionCompletion::Prompt {
                                outcome: UiPromptOutcome::CoordinatorClosed,
                                ..
                            } => {
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.set_notice("Prompt saved durably · waiting for the session coordinator to reconnect".to_string());
                                    interaction_dirty = true;
                                    terminal_dirty = true;
                                }
                            }
                            UiInteractionCompletion::CoordinatorClosed => {
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.set_notice(
                                        "Session coordinator disconnected · commands will resume after reconnect"
                                            .to_string(),
                                    );
                                    interaction_dirty = true;
                                    terminal_dirty = true;
                                }
                            }
                        }
                    }
                    result = async {
                        dictation_start_task
                            .as_mut()
                            .expect("dictation start branch is guarded")
                            .await
                    }, if dictation_start_task.is_some() => {
                        dictation_start_task = None;
                        if let Some(terminal) = terminal.as_mut() {
                            match result {
                                Ok(Ok(recorder)) => {
                                    dictation_recorder = Some(recorder);
                                    terminal.set_dictation_state(DictationState::Recording);
                                    terminal.set_notice(
                                        "Recording locally · click stop or use the dictate keybinding"
                                            .to_string(),
                                    );
                                }
                                Ok(Err(error)) => {
                                    terminal.set_dictation_state(DictationState::Idle);
                                    terminal.set_notice(format!("Could not start dictation: {error:#}"));
                                }
                                Err(error) => {
                                    terminal.set_dictation_state(DictationState::Idle);
                                    terminal.set_notice(format!("Dictation start task failed: {error}"));
                                }
                            }
                            terminal_dirty = true;
                        }
                    }
                    result = async {
                        dictation_setup_task
                            .as_mut()
                            .expect("dictation setup branch is guarded")
                            .await
                    }, if dictation_setup_task.is_some() => {
                        dictation_setup_task = None;
                        match result {
                            Ok(Ok(backend)) => {
                                let config = backend.config();
                                dictation_backend = Some(backend);
                                dictation_start_task = Some(spawn_dictation_start(config));
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.set_notice("Starting local microphone…".to_string());
                                }
                            }
                            Ok(Err(error)) => {
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.set_dictation_state(DictationState::Idle);
                                    terminal.set_notice(format!("Could not prepare dictation: {error:#}"));
                                }
                            }
                            Err(error) => {
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.set_dictation_state(DictationState::Idle);
                                    terminal.set_notice(format!("Dictation setup task failed: {error}"));
                                }
                            }
                        }
                        terminal_dirty = true;
                    }
                    result = async {
                        dictation_task
                            .as_mut()
                            .expect("dictation completion branch is guarded")
                            .await
                    }, if dictation_task.is_some() => {
                        dictation_task = None;
                        if let Some(terminal) = terminal.as_mut() {
                            terminal.set_dictation_state(DictationState::Idle);
                            match result {
                                Ok(Ok(text)) if !text.is_empty() => terminal.insert_dictation(&text),
                                Ok(Ok(_)) => {}
                                Ok(Err(error)) => {
                                    terminal.set_notice(format!("Dictation failed: {error:#}"));
                                }
                                Err(error) => {
                                    terminal.set_notice(format!("Dictation task failed: {error}"));
                                }
                            }
                            terminal_dirty = true;
                        }
                    }
                    composer_history_result = async {
                        composer_history_task
                            .as_mut()
                            .expect("composer-history task branch is guarded")
                            .await
                    }, if composer_history_task.is_some() => {
                        composer_history_task = None;
                        match composer_history_result {
                            Ok(Ok(composer_history)) => {
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.seed_composer_history(&composer_history);
                                }
                            }
                            Ok(Err(error)) => {
                                tracing::warn!(%error, "could not hydrate composer history after first paint");
                            }
                            Err(error) => {
                                tracing::warn!(%error, "composer history hydration task failed");
                            }
                        }
                    }
                    pending_prompt_result = async {
                        pending_prompt_task
                            .as_mut()
                            .expect("pending-prompt task branch is guarded")
                            .await
                    }, if pending_prompt_task.is_some() => {
                        pending_prompt_task = None;
                        match pending_prompt_result {
                            Ok(Ok(pending_prompt_events)) => {
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.seed_pending_prompt_events(&pending_prompt_events);
                                    terminal_dirty = true;
                                }
                            }
                            Ok(Err(error)) => {
                                tracing::warn!(%error, "could not hydrate pending prompts after first paint");
                            }
                            Err(error) => {
                                tracing::warn!(%error, "pending prompt hydration task failed");
                            }
                        }
                    }
                    team_state_result = async {
                        team_state_task
                            .as_mut()
                            .expect("team-state task branch is guarded")
                            .await
                    }, if team_state_task.is_some() => {
                        team_state_task = None;
                        match team_state_result {
                            Ok(Ok((team_history, team_snapshots, child_histories))) => {
                                child_pending_approvals = child_pending_approval_ids(&team_history);
                                working_subagents = working_subagent_ids(&team_snapshots);
                                sleep_inhibitor.set_children_active(!working_subagents.is_empty());
                                if let Some(terminal) = terminal.as_mut() {
                                    seed_terminal_subagent_threads(
                                        terminal,
                                        &team_snapshots,
                                        &child_histories,
                                    );
                                    terminal_dirty = true;
                                }
                            }
                            Ok(Err(error)) => {
                                tracing::warn!(%error, "could not hydrate subagent history after first paint");
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.finish_child_history_hydration();
                                    terminal_dirty = true;
                                }
                            }
                            Err(error) => {
                                tracing::warn!(%error, "subagent history hydration task failed");
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.finish_child_history_hydration();
                                    terminal_dirty = true;
                                }
                            }
                        }
                    }
                    child_page = async {
                        child_page_task
                            .as_mut()
                            .expect("child-page task branch is guarded")
                            .await
                    }, if child_page_task.is_some()
                        && terminal.as_ref().is_none_or(|terminal| !terminal.is_inspecting_action()) => {
                        child_page_task = None;
                        if let Some(terminal) = terminal.as_mut() {
                            terminal.set_history_page_loading(false);
                            match child_page {
                                Ok((child_id, Ok(older))) => terminal.prepend_child_history(child_id, older),
                                Ok((child_id, Err(error))) => {
                                    tracing::warn!(%child_id, %error, "could not load an older subagent page");
                                }
                                Err(error) => tracing::warn!(%error, "older subagent page task failed"),
                            }
                            terminal_dirty = true;
                        }
                    }
                    Some(child_history) = child_history_tasks.join_next(), if !child_history_tasks.is_empty() => {
                        let Ok((child_id, result)) = child_history else {
                            continue;
                        };
                        if let Some(terminal) = terminal.as_mut() {
                            match result {
                                Ok(events) => terminal.seed_child_history(child_id, &events),
                                Err(error) => {
                                    tracing::warn!(%child_id, %error, "could not load subagent transcript history");
                                    terminal.defer_child_history(child_id);
                                }
                            }
                            terminal_dirty = true;
                        }
                    }
                    history_page_result = async {
                        history_page_task
                            .as_mut()
                            .expect("history-page task branch is guarded")
                            .await
                    }, if history_page_task.is_some()
                        && terminal.as_ref().is_none_or(|terminal| !terminal.is_inspecting_action()) => {
                        history_page_task = None;
                        if let Some(terminal) = terminal.as_mut() {
                            terminal.set_history_page_loading(false);
                            terminal_dirty = true;
                        }
                        match history_page_result {
                            Ok(Ok(older)) if older.is_empty() => {
                                history_start_reached = true;
                            }
                            Ok(Ok(older)) => {
                                if let Some(before) = older
                                    .iter()
                                    .map(|event| event.sequence)
                                    .filter(|sequence| *sequence > 0)
                                    .min()
                                {
                                    history_page_before_sequence = before;
                                }
                                merge_tui_history_page(&mut history, older);
                                history_start_reached = history_page_before_sequence <= 1;
                                if let Some(terminal) = terminal.as_mut() {
                                    if live_transcript_events.is_empty() {
                                        terminal.replace_history(&history);
                                    } else {
                                        let mut retained = Vec::with_capacity(
                                            history.len() + live_transcript_events.len(),
                                        );
                                        retained.extend(
                                            history
                                                .iter()
                                                .filter(|event| event.sequence > 0)
                                                .cloned(),
                                        );
                                        retained.extend(live_transcript_events.iter().cloned());
                                        terminal.replace_history(&retained);
                                    }
                                    terminal.seed_session_state(delivered_projection.state());
                                    terminal_dirty = true;
                                }
                            }
                            Ok(Err(error)) => {
                                tracing::warn!(%error, "could not load an older transcript page");
                            }
                            Err(error) => {
                                tracing::warn!(%error, "older transcript page task failed");
                            }
                        }
                    }
                    revert_result = async {
                        revert_fork_task
                            .as_mut()
                            .expect("revert-fork task branch is guarded")
                            .await
                    }, if revert_fork_task.is_some() => {
                        match revert_result {
                            Ok(Ok(fork_id)) => {
                                resume_session = Some(fork_id);
                                break;
                            }
                            Ok(Err(error)) => {
                                let message = format!("Revert failed; keeping the original session: {error:#}");
                                tracing::warn!(%session_id, %error, "session revert failed");
                                rewind_prompt = None;
                                resume_session = Some(session_id);
                                exit_notice = Some(message);
                                break;
                            }
                            Err(error) => {
                                let message = format!("Revert failed; keeping the original session: {error}");
                                tracing::warn!(%session_id, %error, "session revert task failed");
                                rewind_prompt = None;
                                resume_session = Some(session_id);
                                exit_notice = Some(message);
                                break;
                            }
                        }
                    }
                    _ = interaction_tick.tick(), if terminal.is_some() && interaction_dirty => {
                        let terminal = terminal.as_mut().expect("terminal");
                        if terminal.has_pending_scroll_frame() {
                            terminal.advance_scroll_frame();
                        }
                        let started = std::time::Instant::now();
                        terminal.draw_for_interaction()?;
                        tui_timing.observe("interaction_draw", started.elapsed(), 0);
                        tui_timing.observe_key_paint();
                        interaction_dirty = false;
                    }
                    _ = render_tick.tick(), if terminal.is_some() && terminal_dirty && !input_pending => {
                        if tool_started_frame_hold_until
                            .is_some_and(|until| tokio::time::Instant::now() < until)
                        {
                            continue;
                        }
                        tool_started_frame_hold_until = None;
                        let terminal = terminal.as_mut().expect("terminal");
                        let interaction_frame = terminal.has_pending_scroll_frame();
                        terminal.advance_scroll_frame();
                        if let Some(child_id) = terminal.take_child_history_request() {
                            let child_store = Arc::clone(&store);
                            child_history_tasks.spawn(async move {
                                (child_id, child_authored_history(child_store.as_ref(), child_id).await)
                            });
                        }
                        if child_page_task.is_none()
                            && let Some((child_id, before)) = terminal.take_child_history_page_request()
                        {
                            terminal.set_history_page_loading(true);
                            let page_store = Arc::clone(&store);
                            child_page_task = Some(tokio::spawn(async move {
                                (
                                    child_id,
                                    older_child_history(page_store.as_ref(), child_id, before).await,
                                )
                            }));
                        }
                        let history_requested = terminal.take_history_page_request();
                        if history_requested && !history_start_reached {
                            terminal.set_history_page_loading(true);
                            if history_page_task.is_none() {
                                let before = history_page_before_sequence;
                                let history_store = Arc::clone(&store);
                                history_page_task = Some(tokio::spawn(async move {
                                    older_tui_history(history_store.as_ref(), session_id, before).await
                                }));
                            }
                        }
                        let draw_started = std::time::Instant::now();
                        terminal.draw()?;
                        tui_timing.observe("frame_draw", draw_started.elapsed(), 0);
                        tui_timing.observe_key_paint();
                        interaction_dirty = false;
                        let next_interval = responsive_tui_frame_interval(
                            tui_fps,
                            tui_streaming_fps,
                            draw_started.elapsed(),
                            interaction_frame,
                            streaming_frame_pending,
                        );
                        streaming_frame_pending = false;
                        if next_interval != render_frame_interval {
                            render_frame_interval = next_interval;
                            render_tick = tui_render_interval(render_frame_interval);
                        }
                        terminal_dirty = terminal.has_pending_scroll_frame();
                    }
                    _ = activity_tick.tick(), if !input_pending && !streaming_frame_pending
                        && last_stream_text_at.is_none_or(|at| at.elapsed() >= STREAM_BURST_IDLE_GAP)
                        && terminal.as_ref().is_some_and(|terminal| {
                        terminal_needs_activity_tick(status)
                            || terminal.has_running_tool()
                            || terminal.has_active_subagents()
                            || terminal.has_active_splash_animation()
                            || terminal.has_ultrathink_animation()
                            || terminal.is_history_page_loading()
                            || terminal.has_pending_scroll_frame()
                    }) => {
                        let terminal = terminal.as_mut().expect("terminal");
                        if terminal.has_pending_scroll_frame() {
                            terminal.advance_scroll_frame();
                        }
                        terminal.draw_for_activity()?;
                        interaction_dirty = false;
                    }
                    _ = tool_timer_tick.tick(), if !input_pending && !streaming_frame_pending
                        && last_stream_text_at.is_none_or(|at| at.elapsed() >= STREAM_BURST_IDLE_GAP)
                        && terminal.as_ref().is_some_and(BorgTerminal::has_running_tool) => {
                        let terminal = terminal.as_mut().expect("terminal");
                        if terminal.running_tool_timer_refresh_due() {
                            terminal.draw_for_activity()?;
                            interaction_dirty = false;
                        }
                    }
                    _ = idle_tick.tick(), if !input_pending && !streaming_frame_pending
                        && last_stream_text_at.is_none_or(|at| at.elapsed() >= STREAM_BURST_IDLE_GAP)
                        && terminal.as_ref().is_some_and(|terminal| {
                        terminal_needs_idle_tick(
                            terminal.has_expiring_notice(),
                            terminal.has_blinking_cursor(),
                        )
                    }) => {
                        terminal
                            .as_mut()
                            .expect("terminal")
                            .draw_for_activity()?;
                        interaction_dirty = false;
                    }
                    _ = cache_tick.tick(), if terminal.as_ref().is_some_and(
                        crate::terminal_ui::BorgTerminal::has_cache_idle_timer
                    ) => {
                        terminal_dirty = true;
                    }
                    _ = update_tick.tick() => {
                        sleep_inhibitor.refresh();
                        if let Some(notice) = crate::updater::manual_update_notice()
                            && displayed_update_notice.as_deref() != Some(notice.as_str())
                        {
                            displayed_update_notice = Some(notice.clone());
                            if let Some(terminal) = terminal.as_mut() {
                                terminal.set_notice(notice);
                                terminal_dirty = true;
                            } else {
                                eprintln!("\n  {notice}\n");
                            }
                        }
                    }
                    _ = agent_config_tick.tick(), if interactive && agent_config_poll_task.is_none() => {
                        let config_path = args.config.clone();
                        let signature_path = agent_config_path.clone();
                        let observed_signature = agent_config_signature;
                        agent_config_poll_task = Some(tokio::task::spawn_blocking(move || {
                            let signature = agent_config_file_signature(signature_path.as_deref());
                            let config = (signature != observed_signature).then(|| {
                                AgentConfig::load(config_path.as_deref())
                                    .map_err(|error| format!("{error:#}"))
                            });
                            (signature, config)
                        }));
                    }
                    _ = blu_tick.tick(), if interactive && blu_discovery_task.is_none() => {
                        let discovery_cwd = cwd.clone();
                        let discovery_capabilities = agent_config.capabilities.clone();
                        let extension_config = agent_config.extensions.clone();
                        let config_path = args.config.clone();
                        blu_discovery_task = Some(tokio::task::spawn_blocking(move || {
                            let (catalog, servers, workflows) = crate::extensions::discover(
                                &discovery_cwd,
                                &discovery_capabilities,
                                &extension_config,
                            )?;
                            let customization = if catalog.has_errors() {
                                None
                            } else {
                                let mut next_agent_config = AgentConfig::load(config_path.as_deref())?;
                                let mut next_editor_preferences = EditorPreferences::load()?;
                                catalog.apply_editor_customization(
                                    &mut next_editor_preferences,
                                    &mut next_agent_config,
                                )?;
                                Some((next_agent_config, next_editor_preferences))
                            };
                            Ok((catalog, servers, workflows, customization))
                        }));
                    }
                    blu_result = async {
                        blu_discovery_task
                            .as_mut()
                            .expect("Blu discovery branch is guarded")
                            .await
                    }, if blu_discovery_task.is_some() => {
                        blu_discovery_task = None;
                        match blu_result {
                            Ok(Ok((
                                next_catalog,
                                next_extension_servers,
                                next_extension_workflows,
                                customization,
                            )))
                                if next_catalog.revision != observed_extension_revision =>
                            {
                                observed_extension_revision = next_catalog.revision.clone();
                                if !next_catalog.has_errors() {
                                    last_blu_discovery_error = None;
                                    let (next_agent_config, next_editor_preferences) = customization
                                        .expect("valid Blu discovery includes editor customization");
                                    let mut servers = agent_config.external_mcp_servers();
                                    servers.extend(next_extension_servers);
                                    live_extension_executor.replace_runtime_extensions_with_api(
                                        servers,
                                        next_catalog.active_skill_roots(),
                                        next_extension_workflows,
                                        next_catalog.api_snapshot(),
                                    );
                                    extension_catalog = next_catalog;
                                    agent_config.keybindings = next_agent_config.keybindings;
                                    agent_config.commands.aliases = next_agent_config.commands.aliases;
                                    editor_preferences = next_editor_preferences;
                                    tui_fps = tui_refresh_rate(u64::from(
                                        editor_preferences.presentation.refresh_rate_fps,
                                    ));
                                    tui_streaming_fps = tui_streaming_refresh_rate(u64::from(
                                        editor_preferences.presentation.streaming_refresh_rate_fps,
                                    ));
                                    prevent_sleep = editor_preferences.interaction.prevent_sleep;
                                    prevent_lid_sleep = editor_preferences.interaction.prevent_lid_sleep;
                                    sleep_inhibitor.set_enabled(prevent_sleep);
                                    sleep_inhibitor.set_lid_enabled(prevent_lid_sleep);
                                    steer_active_turn = editor_preferences.interaction.active_messages
                                        == ActiveMessageBehavior::Steer;
                                    if let Some(terminal) = terminal.as_mut() {
                                        terminal.reload_keybindings(&agent_config.keybindings)?;
                                        terminal.set_diff_expansion(
                                            editor_preferences.presentation.effective_diff_expansion(),
                                        );
                                        terminal.set_auto_expand_tools(
                                            editor_preferences.presentation.auto_expand_tools,
                                        );
                                        terminal.set_auto_expand_thinking(
                                            editor_preferences.presentation.auto_expand_thinking,
                                        );
                                        terminal.set_tool_click_behavior(
                                            editor_preferences.presentation.tool_click_behavior,
                                        );
                                        terminal.set_response_streaming(
                                            editor_preferences.presentation.response_streaming,
                                        );
                                        terminal.set_action_descriptors(
                                            editor_preferences.presentation.action_descriptors,
                                        );
                                        terminal.set_running_sweeps(
                                            editor_preferences.presentation.running_sweeps,
                                        );
                                        terminal.set_composer_cursor_style(
                                            editor_preferences.presentation.composer_cursor_style,
                                        );
                                        terminal.set_wrap_action_rows(
                                            editor_preferences.presentation.wrap_action_rows,
                                        );
                                        terminal.set_show_action_done_at(
                                            editor_preferences.presentation.show_action_done_at,
                                        );
                                        terminal.set_ui_language(
                                            editor_preferences.presentation.ui_language,
                                        );
                                        terminal.set_layout_preferences(&editor_preferences.layout);
                                        terminal.set_capture_preferences(&editor_preferences.capture);
                                        terminal.set_helper_preferences(&editor_preferences.interaction);
                                        terminal.set_streaming_refresh_rate(u64::from(editor_preferences.presentation.streaming_refresh_rate_fps));
                                        terminal.set_completion_alerts(
                                            editor_preferences.interaction.completion_notifications,
                                            editor_preferences.interaction.completion_sound,
                                        );
                                        terminal.set_auto_copy_selection(
                                            editor_preferences.interaction.auto_copy_selection,
                                        );
                                        terminal.set_key_hints(editor_preferences.interaction.key_hints);
                                        terminal.set_transcript_labels(
                                            editor_preferences.transcript.user_label.clone(),
                                            editor_preferences.transcript.assistant_label.clone(),
                                        );
                                        terminal.set_transcript_colors(&editor_preferences.transcript);
                                        terminal.set_extension_commands(
                                            extension_catalog.api_snapshot().commands,
                                        );
                                        terminal.set_notice(
                                            "Blu reloaded · editor and extension APIs are live · runtime applies next turn"
                                                .to_string(),
                                        );
                                        terminal_dirty = true;
                                    }
                                } else {
                                    let count = next_catalog.error_count();
                                    let first = next_catalog
                                        .diagnostics
                                        .iter()
                                        .find(|diagnostic| {
                                            diagnostic.level
                                                == crate::extensions::ExtensionDiagnosticLevel::Error
                                        })
                                        .map(|diagnostic| diagnostic.message.as_str());
                                    let message = match first {
                                        Some(first) => format!(
                                            "{count} diagnostic{} rejected the reload; first: {first}",
                                            if count == 1 { "" } else { "s" },
                                        ),
                                        None => format!(
                                            "{count} diagnostic{} rejected the reload",
                                            if count == 1 { "" } else { "s" },
                                        ),
                                    };
                                    last_blu_discovery_error = Some(message);
                                    if let Some(terminal) = terminal.as_mut() {
                                        terminal.set_notice(format!(
                                            "Blu kept the last-known-good catalog · {count} diagnostic{} · run `borg extensions doctor`",
                                            if count == 1 { "" } else { "s" },
                                        ));
                                        terminal_dirty = true;
                                    }
                                }
                            }
                            Ok(Ok((next_catalog, _, _, _))) => {
                                if !next_catalog.has_errors() {
                                    last_blu_discovery_error = None;
                                }
                            }
                            Ok(Err(error)) => {
                                let message = format!("{error:#}");
                                if last_blu_discovery_error.as_deref() != Some(message.as_str())
                                    && let Some(terminal) = terminal.as_mut()
                                {
                                    terminal.set_notice(format!(
                                        "Blu kept the last-known-good catalog · {message}"
                                    ));
                                    terminal_dirty = true;
                                }
                                last_blu_discovery_error = Some(message);
                            }
                            Err(error) => {
                                let message = format!("Blu discovery task failed: {error}");
                                if last_blu_discovery_error.as_deref() != Some(message.as_str())
                                    && let Some(terminal) = terminal.as_mut()
                                {
                                    terminal.set_notice(format!(
                                        "Blu kept the last-known-good catalog · {message}"
                                    ));
                                    terminal_dirty = true;
                                }
                                last_blu_discovery_error = Some(message);
                            }
                        }
                    }
                    event = async {
                        if queued_session_events.is_empty() {
                            queued_session_events.push_back(session_events.recv().await?);
                        }
                        pull_ready_session_events(&mut queued_session_events, &mut session_events);
                        queued_session_events.pop_front()
                    }, if !input_pending && projection_gap_repair_task.is_none()
                        && (session_event_stream_open || !queued_session_events.is_empty()) => {
                        let drain_started = std::time::Instant::now();
                        let mut drained = 0;
                        let mut immediate_frame_deferred = false;
                        let mut incoming_event = event;
                        loop {
                            let Some(event) = incoming_event.take() else {
                                session_event_stream_open = false;
                                if revert_fork_task.is_none()
                                    && let Some(sequence) = take_revert_ready_to_fork(
                                        &mut pending_revert_sequence,
                                        status,
                                        true,
                                    )
                                {
                                    // A closed event stream means the actor cannot append
                                    // more events. Fork the immutable historical prefix
                                    // even if its final Stopped projection was not seen.
                                    revert_fork_task = Some(spawn_revert_fork(
                                        Arc::clone(&store),
                                        session_id,
                                        sequence,
                                    ));
                                }
                                if revert_fork_task.is_none() {
                                    break 'session;
                                }
                                continue 'session;
                            };
                            // A periodic replay may beat the original live send.
                            // Never render its later arrival twice or roll state back.
                            if event.sequence > 0
                                && event.sequence <= delivered_projection.state().latest_sequence
                            {
                                continue 'session;
                            }
                            if event.sequence > delivered_projection.state().latest_sequence.saturating_add(1) {
                                projection_gap_repair_task = Some(tokio::spawn(load_projection_gap(
                                    Arc::clone(&store),
                                    delivered_projection.state().latest_sequence,
                                    event,
                                )));
                                continue 'session;
                            }
                            let event_age_ms = chrono::Utc::now()
                                .signed_duration_since(event.created_at)
                                .num_milliseconds()
                                .max(0) as u64;
                            let queued_events = queued_session_events.len() + session_events.len();
                            let schema_rejected = local_owner_rejected_newer_schema(&event);
                            let handoff_stale_owner = stale_local_owner
                                && stale_owner_handoff_task.is_none()
                                && (schema_rejected
                                    || matches!(
                                        event.kind,
                                        SessionEventKind::StatusChanged {
                                            status: SessionStatus::Ready,
                                            ..
                                        } | SessionEventKind::SubagentActivity { .. }
                                    ));
                            if let Some(server) = control_server.as_ref() {
                                server.publish_live_event(&event);
                            }
                            delivered_projection.observe(&event)?;
                            if let Some(timing) = prompt_timing.as_mut() {
                                match &event.kind {
                                    SessionEventKind::Message { message_id, .. }
                                        if *message_id == timing.message_id && timing.host.is_none() =>
                                    {
                                        timing.host = Some(std::time::Instant::now());
                                        if !timing.idle {
                                            timing.log(None);
                                            prompt_timing = None;
                                        }
                                    }
                                    SessionEventKind::StatusChanged {
                                        status: SessionStatus::Running,
                                        ..
                                    } if timing.host.is_some() => {
                                        timing.log(Some(std::time::Instant::now()));
                                        prompt_timing = None;
                                    }
                                    _ => {}
                                }
                            }
                            if let Some(message_id) = committed_prompt_id(&event.kind) {
                                pending_prompt_ids.remove(&message_id);
                                local_prompt_admissions
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                    .remove(&message_id);
                            } else if let SessionEventKind::PromptRecalled { message_id, .. } = &event.kind {
                                pending_prompt_ids.remove(message_id);
                                local_prompt_admissions
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                    .remove(message_id);
                            }
                            if let SessionEventKind::StatusChanged { status: next, .. } = &event.kind {
                                status = *next;
                                saw_running |= *next == SessionStatus::Running;
                                sleep_inhibitor.set_turn_active(matches!(
                                    next,
                                    SessionStatus::Starting
                                        | SessionStatus::Running
                                        | SessionStatus::WaitingForApproval
                                ));
                                if revert_fork_task.is_none()
                                    && let Some(sequence) = take_revert_ready_to_fork(
                                        &mut pending_revert_sequence,
                                        *next,
                                        false,
                                    )
                                {
                                    revert_fork_task = Some(spawn_revert_fork(
                                        Arc::clone(&store),
                                        session_id,
                                        sequence,
                                    ));
                                    if let Some(terminal) = terminal.as_mut() {
                                        terminal.set_notice("Session stopped · creating reverted session…");
                                        terminal_dirty = true;
                                    }
                                }
                            }
                            // Sits outside the match below because status-only activity
                            // carries no child event, and those are the transitions here.
                            if let SessionEventKind::SubagentActivity { agent, .. } = &event.kind {
                                if subagent_is_working(agent.status) {
                                    working_subagents.insert(agent.session_id);
                                } else {
                                    working_subagents.remove(&agent.session_id);
                                }
                                sleep_inhibitor.set_children_active(!working_subagents.is_empty());
                            }
                            match &event.kind {
                                SessionEventKind::ApprovalRequested { approval_id, .. } => {
                                    pending_approval = Some(approval_id.clone());
                                }
                                SessionEventKind::ApprovalResolved { approval_id, .. }
                                    if pending_approval.as_deref() == Some(approval_id.as_str()) =>
                                {
                                    pending_approval = None;
                                }
                                SessionEventKind::ProviderInteractionRequested {
                                    interaction_id,
                                    kind,
                                    payload,
                                    ..
                                } => {
                                    pending_provider_interaction =
                                        Some((interaction_id.clone(), kind.clone(), payload.clone()));
                                }
                                SessionEventKind::ProviderInteractionResolved { interaction_id, response }
                                    if pending_provider_interaction
                                        .as_ref()
                                        .is_some_and(|(pending_id, _, _)| pending_id == interaction_id) =>
                                {
                                    pending_provider_interaction = None;
                                    if response["status"] == "saved" && response.get("provider").is_some() {
                                        live_extension_executor.replace_configured_model_gateways(agent_config.configured_model_gateways());
                                        if let Some(terminal) = terminal.as_mut() { terminal.set_commit_model_gateways(agent_config.configured_model_gateways()); }
                                    }
                                }
                                SessionEventKind::GoalUpdated { goal } => {
                                    current_goal = Some(goal.clone());
                                }
                                SessionEventKind::GoalCleared { .. } => {
                                    current_goal = None;
                                }
                                SessionEventKind::PlanUpdated { .. } | SessionEventKind::PlanProjected { .. } => {
                                    current_todos = delivered_projection.state().todos.clone();
                                }
                                SessionEventKind::SessionConfigured {
                                    provider: configured_provider,
                                    model,
                                    effort,
                                    fast,
                                    ultrafast,
                                    response_language,
                                    ..
                                } => {
                                    provider = *configured_provider;
                                    if can_prompt || args.gui_owner {
                                        let last_model = borg_remote::ModelRoute {
                                            provider,
                                            model: model.clone(),
                                            effort: effort.clone(),
                                            allow_api_billing: false,
                                        };
                                        if editor_preferences.interaction.last_model.as_ref()
                                            != Some(&last_model)
                                        {
                                            editor_preferences.interaction.last_model = Some(last_model);
                                            dispatch_editor_preferences_save(
                                                &editor_preferences_tx,
                                                &editor_preferences,
                                            );
                                        }
                                    }
                                    current_model = model.clone();
                                    current_effort = effort.clone();
                                    current_fast = *fast;
                                    current_ultrafast = *ultrafast;
                                    current_response_language = *response_language;
                                }
                                SessionEventKind::UsageUpdated {
                                    input_tokens,
                                    output_tokens,
                                    cached_input_tokens,
                                    cache_creation_input_tokens,
                                    total_tokens,
                                    cost_usd,
                                    ..
                                } => session_usage.add(
                                    *input_tokens,
                                    *output_tokens,
                                    *cached_input_tokens,
                                    *cache_creation_input_tokens,
                                    *total_tokens,
                                    *cost_usd,
                                ),
                                SessionEventKind::SubagentActivity {
                                    agent,
                                    event: Some(child_event),
                                    ..
                                } => match &child_event.kind {
                                    SessionEventKind::ApprovalRequested { approval_id, .. } => {
                                        child_pending_approvals
                                            .insert(agent.session_id, approval_id.clone());
                                    }
                                    SessionEventKind::ApprovalResolved { approval_id, .. }
                                        if child_pending_approvals
                                            .get(&agent.session_id)
                                            .is_some_and(|pending| pending == approval_id) =>
                                    {
                                        child_pending_approvals.remove(&agent.session_id);
                                    }
                                    _ => {}
                                },
                                _ => {}
                            }
                            if schema_rejected && stale_local_owner {
                                tracing::info!(%session_id, "recovering obsolete owner after schema rejection");
                            } else if let Some(terminal) = terminal.as_mut() {
                                let apply_started = std::time::Instant::now();
                                let event_dirtied = terminal.apply_session_event(&event);
                                terminal_dirty |= event_dirtied;
                                tui_timing.observe("event_apply", apply_started.elapsed(), queued_events);
                                let stream_text = session_event_contains_stream_text(&event.kind);
                                // Streamed text suspends the activity ticks only while it
                                // is painted by the render tick. Hidden child deltas do not
                                // dirty the terminal, so they must not stop spinners.
                                let painted_stream_text = stream_text && event_dirtied;
                                let stream_burst_started = painted_stream_text && {
                                    let now = tokio::time::Instant::now();
                                    let started = should_wake_stream_burst(last_stream_text_at, now);
                                    last_stream_text_at = Some(now);
                                    started
                                };
                                if painted_stream_text {
                                    tool_started_frame_hold_until = None;
                                    streaming_frame_pending = true;
                                }
                                if stream_text
                                    && session_event_has_fresh_timestamp(&event.kind)
                                    && event_age_ms < 600_000
                                {
                                    tui_timing.observe("stream_age", std::time::Duration::from_millis(event_age_ms), queued_events);
                                }
                                if stream_burst_started && terminal_dirty {
                                    render_frame_interval = tui_frame_interval(tui_streaming_fps);
                                    render_tick = tui_render_interval(render_frame_interval);
                                }
                                if event.sequence == 0 {
                                    if coalesced_transcript_event(&event.kind)
                                        || matches!(
                                            &event.kind,
                                            SessionEventKind::MessageDelta { .. }
                                                | SessionEventKind::ReasoningBlockDelta { .. }
                                                | SessionEventKind::ReasoningTextDelta { .. }
                                        )
                                    {
                                        live_transcript_events.push_back(event.clone());
                                    }
                                } else if !live_transcript_events.is_empty() {
                                    retire_superseded_live_events(
                                        &mut live_transcript_events,
                                        &event.kind,
                                    );
                                }
                                remember_streamed_history_event(&mut history, &event);
                                if matches!(&event.kind, SessionEventKind::TurnCompleted { .. }) {
                                    // The store retires coalesced live state at every
                                    // terminal turn boundary, including interruption.
                                    if history_has_coalesced_events {
                                        history.retain(|event| event.sequence > 0);
                                        history_has_coalesced_events = false;
                                    }
                                    live_transcript_events.clear();
                                }
                                immediate_frame_deferred |= terminal_dirty
                                    && queued_events > 0
                                    && session_event_needs_immediate_frame(&event.kind);
                                if terminal_dirty && queued_events == 0 && !terminal.has_pending_input() && session_event_needs_immediate_frame(&event.kind) {
                                    if render_frame_interval <= ACTIVITY_FRAME_INTERVAL {
                                        let draw_started = std::time::Instant::now();
                                        terminal.draw()?;
                                        tui_timing.observe("immediate_draw", draw_started.elapsed(), queued_events);
                                        let next_interval = responsive_tui_frame_interval(
                                            tui_fps,
                                            tui_streaming_fps,
                                            draw_started.elapsed(),
                                            false,
                                            false,
                                        );
                                        streaming_frame_pending = false;
                                        if next_interval != render_frame_interval {
                                            render_frame_interval = next_interval;
                                            render_tick = tui_render_interval(render_frame_interval);
                                        }
                                        terminal_dirty = terminal.has_pending_scroll_frame();
                                        tool_started_frame_hold_until = Some(
                                            tokio::time::Instant::now() + TOOL_STARTED_FRAME_MIN_DURATION,
                                        );
                                    } else {
                                        terminal.draw_for_activity()?;
                                    }
                                }
                            } else if !detached_from_terminal {
                                render_event(&event, args.json, args.print, &mut rendered)?;
                            }
                            if handoff_stale_owner && working_subagents.is_empty() {
                                let socket_path = control_socket_path.clone();
                                let lock_path = lock_path.clone();
                                let sessions_dir = sessions_dir.clone();
                                let store = Arc::clone(&store);
                                if let Some(terminal) = terminal.as_mut() {
                                    terminal.set_notice("Upgrading the older session owner; queued prompts will resume.");
                                    terminal_dirty = true;
                                }
                                stale_owner_handoff_task = Some(tokio::spawn(async move {
                                    let state = store.state(session_id).await?;
                                    if local_session_owner_uses_current_binary(&sessions_dir, session_id)?
                                        || root_background_work_is_active(&state)
                                        || (!schema_rejected
                                            && !stale_local_owner_can_handoff(&state, false))
                                        || !local_subagents_are_idle(store.as_ref(), session_id).await?
                                    {
                                        return Ok(false);
                                    }
                                    let _writer = stop_stale_local_owner_and_acquire(
                                        &lock_path, &socket_path, session_id,
                                    ).await?;
                                    Ok(true)
                                }));
                            }
                            if pending_approval.is_some() && !can_prompt {
                                let approval_id = pending_approval.take().expect("pending approval");
                                dispatch_ui_command(
                                    &ui_interaction_tx,
                                    HostCommand::Approve {
                                        session_id,
                                        approval_id,
                                        decision: ApprovalDecision::Deny,

                                        expected_request: None, acknowledgement: None, edited_input: None,
                                    },
                                );
                            } else if !detached_from_terminal
                                && pending_provider_interaction
                                .as_ref()
                                .is_some_and(|(_, _, payload)| {
                                    terminal.is_none() && provider_interaction_payload_contains_secret(payload)
                                })
                            {
                                let (interaction_id, kind, _) = pending_provider_interaction
                                    .take()
                                    .expect("pending secret provider interaction");
                                eprintln!(
                                    "\n  Secret provider input requires Borg's rich terminal; request cancelled.\n"
                                );
                                dispatch_ui_command(
                                    &ui_interaction_tx,
                                    HostCommand::RespondToProviderInteraction {
                                        session_id,
                                        interaction_id,
                                        response: cancelled_provider_interaction_response(&kind),

                                        expected_request: None, acknowledgement: None,
                                    },
                                );
                            } else if pending_provider_interaction.is_some() && !can_prompt {
                                let (interaction_id, kind, _) = pending_provider_interaction
                                    .take()
                                    .expect("pending provider interaction");
                                dispatch_ui_command(
                                    &ui_interaction_tx,
                                    HostCommand::RespondToProviderInteraction {
                                        session_id,
                                        interaction_id,
                                        response: cancelled_provider_interaction_response(&kind),

                                        expected_request: None, acknowledgement: None,
                                    },
                                );
                            } else if !detached_from_terminal
                                && pending_approval.is_some()
                                && !args.json
                                && terminal.is_none()
                            {
                                print!("\n  Allow · y   Deny · n › ");
                                io::stdout().flush()?;
                            } else if !detached_from_terminal
                                && interactive
                                && status == SessionStatus::Ready
                                && !args.json
                                && terminal.is_none()
                            {
                                print!("› ");
                                io::stdout().flush()?;
                            }
                            if !interactive
                                && passive_owner_stop_is_safe(status, delivered_projection.state(), !working_subagents.is_empty())
                                && (saw_running || !has_initial_prompt)
                                && !stop_sent
                            {
                                stop_sent = true;
                                dispatch_host_command_without_blocking(
                                    &session_command_tx,
                                    HostCommand::Stop { session_id },
                                );
                            }
                            if handoff_on_safe_boundary
                                && passive_owner_stop_is_safe(status, delivered_projection.state(), !working_subagents.is_empty())
                                && !stop_sent
                            {
                                // The owner has been asked to leave, but a viewer is
                                // attached. Let the in-flight turn finish before closing
                                // this actor so the viewer can acquire the writer lease
                                // without observing an interrupted turn.
                                stop_sent = true;
                                dispatch_host_command_without_blocking(
                                    &session_command_tx,
                                    HostCommand::Stop { session_id },
                                );
                            }
                            drained += 1;
                            if terminal.as_ref().is_some_and(BorgTerminal::has_pending_input) {
                                break;
                            }
                            let Some(next) = next_ready_session_event(
                                &mut queued_session_events,
                                &mut session_events,
                                drain_started,
                                drained,
                            ) else {
                                break;
                            };
                            incoming_event = Some(next);
                        }
                        if immediate_frame_deferred && queued_session_events.is_empty() && session_events.is_empty() {
                            render_tick.reset_immediately();
                        }
                    }
                    line = recv_terminal_line(&mut input), if input_open => {
                        let Some(line) = line else {
                            input_open = false;
                            if let Some(approval_id) = pending_approval.take() {
                                session_command_tx.send(HostCommand::Approve {
                                    session_id,
                                    approval_id,
                                    decision: ApprovalDecision::Deny,

                                    expected_request: None, acknowledgement: None, edited_input: None,
                                }).await.ok();
                            }
                            if let Some((interaction_id, kind, _)) =
                                pending_provider_interaction.take()
                            {
                                session_command_tx
                                    .send(HostCommand::RespondToProviderInteraction {
                                        session_id,
                                        interaction_id,
                                        response: cancelled_provider_interaction_response(&kind),

                                        expected_request: None, acknowledgement: None,
                                    })
                                    .await
                                    .ok();
                            }
                            continue;
                        };
                        last_ctrl_c = None;
                        let line = line?;
                        let expanded = agent_config.expand_command(line.trim());
                        let line = expanded.trim();
                        let previous_preferences = editor_preferences.clone();
                        if line.is_empty() {
                            continue;
                        }
                        if let Some(approval_id) = pending_approval.clone() {
                            let decision = match line {
                                "y" | "yes" => Some(ApprovalDecision::AllowOnce),
                                "n" | "no" | "deny" => Some(ApprovalDecision::Deny),
                                _ => None,
                            };
                            if let Some(decision) = decision {
                                session_command_tx.send(HostCommand::Approve {
                                    session_id,
                                    approval_id,
                                    decision,

                                    expected_request: None, acknowledgement: None, edited_input: None,
                                }).await.ok();
                            } else {
                                print!("  Choose y or n › ");
                                io::stdout().flush()?;
                            }
                            continue;
                        }
                        if let Some((interaction_id, kind, payload)) =
                            pending_provider_interaction.clone()
                        {
                            match provider_interaction_response(&kind, &payload, line) {
                                Ok(response) => {
                                    session_command_tx
                                        .send(HostCommand::RespondToProviderInteraction {
                                            session_id,
                                            interaction_id,
                                            response,

                                            expected_request: None, acknowledgement: None,
                                        })
                                        .await
                                        .ok();
                                }
                                Err(error) => {
                                    eprintln!("\n  {error}\n");
                                    print!("  Answer › ");
                                    io::stdout().flush()?;
                                }
                            }
                            continue;
                        }
                        if line == "/model" {
                            println!(
                                "\n  Model: {}\n  Use /model NAME to change it.\n",
                                current_model.as_deref().unwrap_or("provider default")
                            );
                            continue;
                        }
                        if let Some(choice) = line.strip_prefix("/model-for ") {
                            if let Some((target, model)) = provider_model_choice(choice) {
                                session_command_tx.send(model_selection_command(
                                    session_id, terminal.as_ref().and_then(BorgTerminal::focused_child), provider, target, model,
                                )).await.ok();
                            } else {
                                println!("  Use /model-for PROVIDER MODEL_ID.");
                            }
                            continue;
                        }
                        if let Some(model) = line.strip_prefix("/model ") {
                            let model = model.trim().to_string();
                            let target = CodingProvider::for_model(&model).unwrap_or(provider);
                            session_command_tx
                                .send(model_selection_command(
                                    session_id, terminal.as_ref().and_then(BorgTerminal::focused_child),
                                    provider,
                                    target,
                                    model,
                                ))
                                .await
                                .ok();
                            continue;
                        }
                        if line == "/effort" {
                            println!(
                                "\n  Effort: {}\n  Available: {}\n",
                                current_effort.as_deref().unwrap_or("provider default"),
                                borg_provider::codex_effort_levels().join(", ")
                            );
                            continue;
                        }
                        if let Some(effort) = line.strip_prefix("/effort ") {
                            session_command_tx.send(HostCommand::Configure {
                                session_id,
                                action: SessionConfigAction::SetEffort {
                                    effort: effort.trim().to_string(),
                                },
                            }).await.ok();
                            continue;
                        }
                        if line == "/language" {
                            println!(
                                "\n  Language: {} ({})\n  Available: {}\n",
                                current_response_language.name(),
                                current_response_language.code(),
                                ResponseLanguage::ALL
                                    .map(|language| language.code())
                                    .join(", ")
                            );
                            continue;
                        }
                        if let Some(value) = line.strip_prefix("/language ") {
                            if let Some(language) = ResponseLanguage::parse(value) {
                                session_command_tx
                                    .send(HostCommand::Configure {
                                        session_id,
                                        action: SessionConfigAction::SetResponseLanguage { language },
                                    })
                                    .await
                                    .ok();
                            } else {
                                println!("\n  Unknown language. Use /language to list choices.\n");
                            }
                            continue;
                        }
                        if line == "/ui-language" {
                            let language = editor_preferences.presentation.ui_language;
                            println!(
                                "\n  Interface language: {} ({})\n  Available: {}\n",
                                language.name(),
                                language.code(),
                                UiLanguage::ALL.map(UiLanguage::code).join(", ")
                            );
                            continue;
                        }
                        if let Some(value) = line.strip_prefix("/ui-language ") {
                            if let Some(language) = UiLanguage::parse(value) {
                                editor_preferences.presentation.ui_language = language;
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                println!("\n  Interface language set to {}.\n", language.name());
                            } else {
                                println!(
                                    "\n  Unknown UI language. Use /ui-language to list choices.\n"
                                );
                            }
                            continue;
                        }
                        if line == "/fast" {
                            println!(
                                "\n  Speed tier: {}\n  Use /fast off (standard), /fast on (priority), or /fast ultrafast (Codex/OpenAI premium, access-dependent).\n",
                                if current_ultrafast { "ultrafast" } else if current_fast { "fast" } else { "standard" }
                            );
                            continue;
                        }
                        if line == "/ultrafast" || line.starts_with("/ultrafast ") || line.starts_with("/fast ") {
                            match parse_speed_action(line) {
                                Some(action) => {
                                    session_command_tx.send(HostCommand::Configure { session_id, action }).await.ok();
                                }
                                None => println!("\n  Choose /fast on|off|ultrafast or /ultrafast on|off (Codex/OpenAI premium, access-dependent).\n"),
                            }
                            continue;
                        }
                        if let Some(reset_cmd) = parse_usage_reset_command(line) {
                            match reset_cmd {
                                UsageResetCommand::Cancel => {
                                    if pending_banked_reset.take().is_some() {
                                        println!("\n  Cancelled pending banked reset.\n");
                                    } else {
                                        println!("\n  No banked reset is waiting for confirmation.\n");
                                    }
                                }
                                UsageResetCommand::Confirm => {
                                    if let Some(pending) = pending_banked_reset.take() {
                                        let outcome = execute_banked_reset_redemption(
                                            pending.lane,
                                            pending.account,
                                            pending.reset_id,
                                        )
                                        .await;
                                        if let BankedResetTaskOutcome::Redeemed { notice, card } = outcome {
                                            println!("\n  {notice}");
                                            if let Some(card) = card {
                                                println!("{}\n", indent_usage_summary(&card));
                                            }
                                        }
                                    } else {
                                        println!("\n  Run /usage reset first to inspect available banked resets.\n");
                                    }
                                }
                                UsageResetCommand::Prepare { lane, account } => {
                                    let target_lane = lane.or_else(|| {
                                        borg_remote::provider_usage::provider_lane(provider)
                                    });
                                    match target_lane {
                                        Some(lane) => {
                                            let outcome = prepare_banked_reset(lane, account).await;
                                            if let BankedResetTaskOutcome::Prepared { pending, card, .. } = outcome {
                                                pending_banked_reset = pending;
                                                println!("\n  Banked resets\n{}\n", indent_usage_summary(&card));
                                            }
                                        }
                                        None => println!("\n  {} does not offer redeemable banked resets.\n", provider.label()),
                                    }
                                }
                            }
                            continue;
                        }
                        if let Some(target) = parse_usage_command(line) {
                            match target {
                                Ok(target) => {
                                    let summary = usage_summary(
                                        target.unwrap_or(provider),
                                        &session_usage,
                                        None,
                                    )
                                    .await;
                                    println!(
                                        "\n  Usage\n{}\n",
                                        indent_usage_summary(&summary)
                                    );
                                }
                                Err(error) => eprintln!("\n  {error}\n"),
                            }
                            continue;
                        }
                        if line == "/lsp" {
                            println!("\n{}\n", lsp_support_summary());
                            continue;
                        }
                        if line == "/icons" {
                            println!("\n  Icons: choose /icons nerd or /icons unicode.\n");
                            continue;
                        }
                        if let Some(value) = line.strip_prefix("/icons ") {
                            if let Some(style) = parse_icon_style(value) {
                                editor_preferences.presentation.icons = Some(style);
                                editor_preferences.save_changes(&previous_preferences)?;
                                println!(
                                    "\n  Icons: {}.\n",
                                    match style {
                                        IconStyle::NerdFont => "Nerd Font",
                                        IconStyle::Unicode => "Unicode",
                                    }
                                );
                            } else {
                                eprintln!("\n  Choose /icons nerd or /icons unicode.\n");
                            }
                            continue;
                        }
                        if matches!(
                            line,
                            "/settings" | "/followups" | "/refresh" | "/sleep"
                        ) {
                            println!(
                                "\n  Settings\n  Model: {}\n  Effort: {}\n  Speed tier: {}\n  Active messages: {}\n  Refresh: {tui_fps} FPS\n  Keep machine awake: {}\n  User label: {}\n  Assistant label: {}\n  Use /model NAME, /effort LEVEL, /fast on|off|ultrafast, /ultrafast on|off, /followups steer|queue, /refresh FPS, /sleep lid|idle|off, /user-label TEXT, or /assistant-label TEXT.\n",
                                current_model.as_deref().unwrap_or("provider default"),
                                current_effort.as_deref().unwrap_or("provider default"),
                                if current_ultrafast { "ultrafast" } else if current_fast { "fast" } else { "standard" },
                                if steer_active_turn {
                                    "send now and redirect the current turn"
                                } else {
                                    "send after the current turn finishes"
                                },
                                sleep_setting_label(prevent_sleep, prevent_lid_sleep),
                                editor_preferences.transcript.user_label,
                                editor_preferences.transcript.assistant_label,
                            );
                            continue;
                        }
                        if line == "/colors" {
                            println!("\n{}\n", transcript_colors_summary(&editor_preferences));
                            continue;
                        }
                        if let Some(value) = line.strip_prefix("/color ") {
                            match update_transcript_color(&mut editor_preferences, value)
                                .and_then(|()| editor_preferences.save_changes(&previous_preferences))
                            {
                                Ok(()) => println!("\n{}\n", transcript_colors_summary(&editor_preferences)),
                                Err(error) => eprintln!("\n  {error}\n"),
                            }
                            continue;
                        }
                        if let Some(value) = line.strip_prefix("/followups ") {
                            match value.trim() {
                                "steer" => {
                                    steer_active_turn = true;
                                    editor_preferences.interaction.active_messages =
                                        ActiveMessageBehavior::Steer;
                                }
                                "queue" => {
                                    steer_active_turn = false;
                                    editor_preferences.interaction.active_messages =
                                        ActiveMessageBehavior::Queue;
                                }
                                _ => {
                                    eprintln!("\n  Choose /followups steer or /followups queue.\n");
                                    continue;
                                }
                            }
                            editor_preferences.save_changes(&previous_preferences)?;
                            println!(
                                "\n  Messages sent while Borg works: {}.\n",
                                if steer_active_turn {
                                    "send now and redirect the current turn"
                                } else {
                                    "send after the current turn finishes"
                                }
                            );
                            continue;
                        }
                        if let Some(value) = line.strip_prefix("/refresh streaming ") {
                            match value.trim().parse::<u64>() {
                                Ok(rate @ MIN_TUI_FPS..=MAX_TUI_FPS) => {
                                    tui_streaming_fps = rate;
                                    if let Some(terminal) = terminal.as_mut() { terminal.set_streaming_refresh_rate(rate); }
                                    editor_preferences.presentation.streaming_refresh_rate_fps =
                                        u16::try_from(rate).expect("bounded refresh rate fits u16");
                                    editor_preferences.save_changes(&previous_preferences)?;
                                    println!("\n  Streaming refresh rate set to {rate} FPS.\n");
                                }
                                _ => eprintln!(
                                    "\n  Streaming refresh rate must be between {MIN_TUI_FPS} and {MAX_TUI_FPS} FPS.\n"
                                ),
                            }
                            continue;
                        }
                        if let Some(fps) = line.strip_prefix("/refresh ") {
                            match fps.trim().parse::<u64>() {
                                Ok(fps @ MIN_TUI_FPS..=MAX_TUI_FPS) => {
                                    tui_fps = fps;
                                    render_frame_interval = tui_frame_interval(tui_fps);
                                    render_tick = tui_render_interval(render_frame_interval);
                                    interaction_tick = tui_render_interval(tui_frame_interval(tui_fps));
                                    editor_preferences.presentation.refresh_rate_fps =
                                        u16::try_from(tui_fps).expect("bounded refresh rate fits u16");
                                    editor_preferences.save_changes(&previous_preferences)?;
                                    println!("\n  Refresh rate set to {tui_fps} FPS.\n");
                                }
                                _ => eprintln!(
                                    "\n  Refresh rate must be between {MIN_TUI_FPS} and {MAX_TUI_FPS} FPS.\n"
                                ),
                            }
                            continue;
                        }
                        if let Some(value) = line.strip_prefix("/sleep ") {
                            let Some((enabled, lid)) = parse_sleep_setting(value, prevent_lid_sleep) else {
                                eprintln!("\n  Choose /sleep lid, /sleep idle, or /sleep off.\n");
                                continue;
                            };
                            prevent_sleep = enabled;
                            prevent_lid_sleep = lid;
                            sleep_inhibitor.set_enabled(enabled);
                            sleep_inhibitor.set_lid_enabled(lid);
                            editor_preferences.interaction.prevent_sleep = enabled;
                            editor_preferences.interaction.prevent_lid_sleep = lid;
                            if enabled
                                && lid
                                && sleep_inhibitor.lid_status() == LidSleepStatus::NeedsAuthorization
                            {
                                // Plain mode has no picker; run the system dialog inline.
                                println!("\n  Requesting one-time admin authorization (Touch ID or password)…\n");
                                match authorize_lid_sleep() {
                                    Ok(()) => {
                                        editor_preferences.interaction.lid_sleep_setup =
                                            LidSleepSetup::Authorized;
                                        sleep_inhibitor.invalidate_lid_authorization();
                                    }
                                    Err(error) => {
                                        eprintln!("\n  Lid-close sleep prevention not enabled: {error}.\n")
                                    }
                                }
                            }
                            editor_preferences.save_changes(&previous_preferences)?;
                            println!(
                                "\n  {}.\n",
                                sleep_setting_notice(enabled, lid, sleep_inhibitor.lid_status())
                            );
                            continue;
                        }
                        if let Some(value) = line.strip_prefix("/user-label ") {
                            match update_transcript_label(&mut editor_preferences, true, value)
                                .and_then(|()| editor_preferences.save_changes(&previous_preferences))
                            {
                                Ok(()) => println!(
                                    "\n  User transcript label: {}.\n",
                                    editor_preferences.transcript.user_label
                                ),
                                Err(error) => eprintln!("\n  {error}\n"),
                            }
                            continue;
                        }
                        if let Some(value) = line.strip_prefix("/assistant-label ") {
                            match update_transcript_label(&mut editor_preferences, false, value)
                                .and_then(|()| editor_preferences.save_changes(&previous_preferences))
                            {
                                Ok(()) => println!(
                                    "\n  Assistant transcript label: {}.\n",
                                    editor_preferences.transcript.assistant_label
                                ),
                                Err(error) => eprintln!("\n  {error}\n"),
                            }
                            continue;
                        }
                        if line == "/goal" || line == "/goal view" {
                            print_goal(current_goal.as_ref());
                            continue;
                        }
                        if line.starts_with("/goal ") {
                            match parse_goal_action(line) {
                                Ok(action) => {
                                    session_command_tx.send(HostCommand::Goal {
                                        session_id,
                                        action,
                                    }).await.ok();
                                }
                                Err(error) => eprintln!("\n  {error}"),
                            }
                            continue;
                        }
                        if matches!(line, "/todo" | "/todos" | "/todo view" | "/todos view") {
                            print_todos(&current_todos);
                            continue;
                        }
                        if line.starts_with("/todo ") || line.starts_with("/todos ") {
                            match parse_todo_action(line, &current_todos) {
                                Ok(action) => {
                                    session_command_tx.send(HostCommand::Todo {
                                        session_id,
                                        action,
                                    }).await.ok();
                                }
                                Err(error) => eprintln!("\n  {error}"),
                            }
                            continue;
                        }
                        if line == "/import" {
                            println!("Choose a source: /import codex, /import claude-code, or /import claude-desktop --path EXPORT. Threads and Memory default to selected.");
                            continue;
                        }
                        if let Some(options) = line.strip_prefix("/import ") {
                            match crate::importer::parse_args(options) {
                                Ok(options) => match crate::importer::prepare(&options).await {
                                    Ok(plan) => {
                                        let (threads, memory) = plan.counts();
                                        println!("Found {threads} threads and {memory} memory entries.\n{}\n/import-confirm to copy both; /import-confirm true false for threads only; /import-confirm false true for memory only; /import-cancel to cancel.", plan.warnings.join("\n"));
                                        pending_import = Some(plan);
                                    }
                                    Err(error) => eprintln!("Import failed: {error:#}"),
                                },
                                Err(error) => eprintln!("{error:#}"),
                            }
                            continue;
                        }
                        if line == "/import-cancel" {
                            pending_import = None;
                            println!("Import cancelled. Nothing was copied.");
                            continue;
                        }
                        if line == "/import-confirm" || line.starts_with("/import-confirm ") {
                            let selection = line.strip_prefix("/import-confirm").unwrap_or_default().trim();
                            let flags = match selection { "" | "true true" => Some((true, true)), "true false" => Some((true, false)), "false true" => Some((false, true)), _ => None };
                            if let Some((threads, memory)) = flags && let Some(plan) = pending_import.take() {
                                match crate::importer::execute(plan, threads, memory).await {
                                    Ok(report) => println!("{}", report.summary()),
                                    Err(error) => eprintln!("Import failed: {error:#}"),
                                }
                            } else { eprintln!("Preview a source with /import first and select at least one category."); }
                            continue;
                        }
                        if line == "/resume" {
                            print_recent_sessions(&sessions_dir, durable_store.as_ref(), session_id, &cwd)
                                .await?;
                            continue;
                        }
                        if let Some(target) = line.strip_prefix("/resume ") {
                            match resolve_resume_switch(
                                &sessions_dir,
                                durable_store.as_ref(),
                                session_id,
                                target,
                                session_access,
                                status,
                                !working_subagents.is_empty(),
                            )
                            .await
                            {
                                Ok((target, switch)) => {
                                    tracing::info!(?switch, from = %session_id, to = %target, "switching local session");
                                    resume_session = Some(target);
                                    stop_sent = true;
                                    session_command_tx
                                        .send(HostCommand::Stop { session_id })
                                        .await
                                        .ok();
                                }
                                Err(error) => eprintln!("\n  {error}\n"),
                            }
                            continue;
                        }
                        if line == "/promote" || line.starts_with("/promote ") {
                            match borg_ui::parse_submission(line, provider, PromptDelivery::Steer, &[]) {
                                Ok(borg_ui::FrontendCommand::PromoteAgent(target)) => {
                                    let target = target.unwrap_or_else(|| delivered_projection.state().team_director.as_ref()
                                        .map_or(session_id, |director| director.session_id).to_string());
                                    let _ = session_command_tx.send(HostCommand::Subagent {
                                        session_id,
                                        action: SubagentAction::Promote {
                                            request_id: Uuid::new_v4(), target,
                                            expected_epoch: delivered_projection.state().team_director.as_ref().map_or(0, |director| director.epoch),
                                        },
                                    }).await;
                                }
                                Err(error) => eprintln!("\n  {error}\n"),
                                _ => unreachable!(),
                            }
                            continue;
                        }
                        if let Some(prompt) = director_prompt_command(line) {
                            match prompt {
                                Ok(prompt) => {
                                    let active = matches!(
                                        status,
                                        SessionStatus::Starting
                                            | SessionStatus::Running
                                            | SessionStatus::WaitingForApproval
                                    );
                                    let delivery = director_prompt_delivery(
                                        active,
                                        provider,
                                        steer_active_turn,
                                        current_model.as_deref(),
                                    );
                                    let message_id = Uuid::new_v4();
                                    if session_command_tx
                                        .send(director_prompt_host_command(
                                            session_id,
                                            delivered_projection.state().team_director.as_ref()
                                                .map(|director| director.session_id).filter(|id| *id != session_id),
                                            message_id,
                                            prompt,
                                            Vec::new(),
                                            delivery,
                                        ))
                                        .await
                                        .is_err()
                                    {
                                        eprintln!("\n  Could not reach the director thread.\n");
                                    }
                                }
                                Err(error) => eprintln!("\n  {error}\n"),
                            }
                            continue;
                        }
                        if let Some(command) = persistent_sidecar_command(line) {
                            match command {
                                Ok((sidecar, intent)) => {
                                    let active = matches!(
                                        status,
                                        SessionStatus::Starting
                                            | SessionStatus::Running
                                            | SessionStatus::WaitingForApproval
                                    );
                                    let delivery = if active {
                                        running_input(
                                            line,
                                            provider,
                                            steer_active_turn,
                                            current_model.as_deref(),
                                        )
                                        .0
                                    } else {
                                        PromptDelivery::Steer
                                    };
                                    for command in persistent_sidecar_commands(
                                        session_id,
                                        sidecar,
                                        &intent,
                                        Uuid::new_v4(),
                                        &[],
                                        delivery,
                                    ) {
                                        if session_command_tx.send(command).await.is_err() {
                                            break;
                                        }
                                    }
                                }
                                Err(error) => eprintln!("\n  {error}\n"),
                            }
                            continue;
                        }
                        match line {
                            "/help" => print_agent_help(),
                            "/main" | "/focus" => {
                                println!("  director {}", delivered_projection.state().team_director.as_ref()
                                    .map_or("/root", |director| director.path.as_str()));
                            }
                            "/compact" => {
                                session_command_tx
                                    .send(HostCommand::Compact { session_id })
                                    .await
                                    .ok();
                            }
                            "/clear" => {
                                session_command_tx
                                    .send(HostCommand::ClearContext { session_id })
                                    .await
                                    .ok();
                            }
                            "/login" => {
                                // The prompt reads stdin, so codes are not taken from it here.
                                terminal_subscription_login(provider, None, false).await?;
                                lifecycle_executor.stop_session(session_id).await?;
                                println!("  Signed in. Retry your message.");
                            }
                            "/quit" | "/exit" => {
                                user_requested_exit = true;
                                if owner_shutdown_should_handoff_to_viewer(
                                    session_access,
                                    status,
                                    local_prompt_submission_pending(
                                        &pending_prompt_ids,
                                        &local_prompt_admissions,
                                    ),
                                    !working_subagents.is_empty(),
                                    control_server.as_ref(),
                                ) {
                                    handoff_on_safe_boundary = true;
                                    detached_from_terminal = true;
                                } else {
                                    stop_sent = true;
                                    session_command_tx.send(HostCommand::Stop { session_id }).await.ok();
                                }
                            }
                            "/interrupt" | "/stop" => {
                                let command = delivered_projection.state().team_director.as_ref()
                                    .filter(|director| director.session_id != session_id)
                                    .map_or(HostCommand::Interrupt { session_id }, |director| HostCommand::Subagent {
                                        session_id,
                                        action: SubagentAction::Interrupt {
                                            request_id: Uuid::new_v4(), target: director.session_id.to_string(),
                                        },
                                    });
                                session_command_tx.send(command).await.ok();
                            }
                            _ => {
                                let active = matches!(
                                    status,
                                    SessionStatus::Starting
                                        | SessionStatus::Running
                                        | SessionStatus::WaitingForApproval
                                );
                                let (delivery, text) = if active {
                                    running_input(
                                        line,
                                        provider,
                                        steer_active_turn,
                                        current_model.as_deref(),
                                    )
                                } else {
                                    idle_input(line)
                                };
                                if !text.is_empty() {
                                    let message_id = Uuid::new_v4();
                                    let target = delivered_projection.state().team_director.as_ref()
                                        .map(|director| director.session_id).filter(|id| *id != session_id);
                                    persist_prompt_admission(
                                        store.as_ref(),
                                        target.unwrap_or(session_id),
                                        message_id,
                                        &text,
                                        &[],
                                        delivery,
                                    )
                                    .await?;
                                    pending_prompt_ids.insert(message_id);
                                    if session_command_tx.send(director_prompt_host_command(
                                        session_id, target, message_id, text, Vec::new(), delivery,
                                    )).await.is_err() {
                                        tracing::warn!(
                                            %message_id,
                                            "durably admitted prompt is waiting for the session actor to reconnect"
                                        );
                                    }
                                }
                            }
                        }
                    }
                    terminal_event = recv_terminal_event(&mut terminal), if terminal.is_some() => {
                        let terminal_event = match terminal_event {
                            Some(Ok(event)) => event,
                            failed => {
                                let failure = failed
                                    .and_then(Result::err)
                                    .map_or_else(|| "input stream ended".to_string(), |error| error.to_string());
                                tracing::warn!(%session_id, %failure, "terminal input failed; detaching it");
                                let attached_prompt_pending = local_prompt_submission_pending(
                                    &pending_prompt_ids,
                                    &local_prompt_admissions,
                                );
                                let handoff_to_viewer = owner_shutdown_should_handoff_to_viewer(
                                    session_access,
                                    status,
                                    attached_prompt_pending,
                                    !working_subagents.is_empty() || root_background_work_is_active(delivered_projection.state()),
                                    control_server.as_ref(),
                                );
                                let terminal_draft = terminal
                                    .as_ref()
                                    .and_then(BorgTerminal::composer_draft);
                                shutdown_terminal(&mut terminal, &crash_context.tui_active).await;
                                if !session_access.is_attached()
                                    && (should_detach_on_terminal_loss(
                                        status, attached_prompt_pending, !working_subagents.is_empty() || root_background_work_is_active(delivered_projection.state()),
                                    ) || handoff_to_viewer)
                                {
                                    if detached_prompt.is_none() {
                                        detached_prompt = terminal_draft;
                                    }
                                    handoff_on_safe_boundary |= handoff_to_viewer;
                                    detached_from_terminal = true;
                                    continue;
                                }
                                stop_sent = true;
                                user_requested_exit = true;
                                exit_notice = Some(format!(
                                    "Terminal input was lost ({failure}); Borg stopped the idle local session."
                                ));
                                dispatch_host_command_without_blocking(
                                    &session_command_tx,
                                    HostCommand::Stop { session_id },
                                );
                                continue;
                            }
                        };
                        if terminal_event.is_escape()
                            && let Some(read_at) = borg_tui::take_last_escape_read()
                        {
                            tracing::info!(%session_id, key_queue_ms = read_at.elapsed().as_millis(), "tui escape received");
                        }
                        // Resume hydration is deliberately deferred until after the
                        // first paint. Never await it from a key handler: even history
                        // recall must leave the input/render loop schedulable while
                        // the store or the filesystem is slow.
                        if terminal_event.is_up() {
                            let should_wait_for_composer_history = terminal
                                .as_ref()
                                .is_some_and(|terminal| {
                                    !terminal.has_composer_history() && terminal.up_may_recall_history()
                                });
                            let should_wait_for_pending_prompts = terminal.as_ref().is_some_and(|terminal| {
                                terminal.has_empty_composer_text() && !terminal.has_active_queued_prompts()
                            });
                            if (should_wait_for_composer_history && composer_history_task.is_some())
                                || (should_wait_for_pending_prompts && pending_prompt_task.is_some())
                            {
                                terminal
                                    .as_mut()
                                    .expect("terminal")
                                    .set_notice("Prompt history is still loading".to_string());
                            }
                        }
                        if terminal_event.indicates_human_focus() {
                            if let Some(server) = control_server.as_ref() {
                                server.record_human_focus();
                            } else {
                                let now = std::time::Instant::now();
                                let should_ping = terminal_event.is_focus_gained()
                                    || last_attached_focus_ping.is_none_or(|last| {
                                        now.duration_since(last)
                                            >= std::time::Duration::from_millis(400)
                                    });
                                if should_ping {
                                    last_attached_focus_ping = Some(now);
                                    let focus_socket = control_socket_path.clone();
                                    tokio::spawn(async move {
                                        record_local_session_focus(&focus_socket).await;
                                    });
                                }
                            }
                        }
                        let input_is_interaction = terminal_event.is_interaction_input();
                        let interaction_may_change_transcript =
                            terminal_event.may_change_transcript_view();
                        let terminal_dirty_before_input = terminal_dirty;
                        let input_started = std::time::Instant::now();
                        let action = terminal.as_mut().expect("terminal").handle_event(terminal_event)?;
                        tui_timing.observe("input_handle", input_started.elapsed(), 0);
                        let action_is_none = matches!(&action, UiAction::None);
                        let event_redraw_needed = terminal
                            .as_mut()
                            .expect("terminal")
                            .take_event_redraw_needed();
                        terminal_dirty |= event_redraw_needed;
                        if should_schedule_interaction_frame(
                            input_is_interaction,
                            event_redraw_needed,
                            !terminal.as_ref().expect("terminal").is_launch_screen(),
                        ) {
                            interaction_dirty = true;
                            if action_is_none {
                                terminal_dirty = terminal_dirty_before_input
                                    || interaction_may_change_transcript
                                    || terminal
                                        .as_ref()
                                        .expect("terminal")
                                        .has_pending_scroll_frame();
                            }
                        }
                        if action_is_none
                            && event_redraw_needed
                            && terminal.as_ref().expect("terminal").is_launch_screen()
                        {
                            terminal.as_mut().expect("terminal").draw()?;
                            terminal_dirty = false;
                            interaction_dirty = false;
                        }
                        match action {
                            UiAction::None => {}
                            UiAction::PromoteAgent { target, expected_epoch } => {
                                dispatch_ui_command(
                                    &ui_interaction_tx,
                                    HostCommand::Subagent {
                                        session_id,
                                        action: SubagentAction::Promote {
                                            request_id: Uuid::new_v4(),
                                            target,
                                            expected_epoch,
                                        },
                                    },
                                );
                            }
                            UiAction::ToggleGoal { action } => {
                                let terminal = terminal.as_mut().expect("terminal");
                                let changed = terminal.optimistically_apply_goal_action(&action);
                                if changed
                                    && matches!(&action, GoalAction::Resume)
                                    && !matches!(
                                        status,
                                        SessionStatus::Starting
                                            | SessionStatus::Running
                                            | SessionStatus::WaitingForApproval
                                    )
                                {
                                    status = SessionStatus::Starting;
                                    sleep_inhibitor.set_turn_active(true);
                                }
                                interaction_dirty = true;
                                terminal_dirty = true;
                                if !dispatch_host_command_without_blocking(
                                    &session_command_tx,
                                    HostCommand::Goal {
                                        session_id,
                                        action,
                                    },
                                ) {
                                    terminal.set_notice("Could not reach the session actor");
                                }
                            }
                            UiAction::Approve { target, decision } => {
                                if let Some(target) = target {
                                    if let Some(approval_id) =
                                        child_pending_approvals.get(&target).cloned()
                                    {
                                        dispatch_ui_command(
                                            &ui_interaction_tx,
                                            HostCommand::Subagent {
                                                session_id,
                                                action: SubagentAction::Approve {
                                                    request_id: Uuid::new_v4(),
                                                    target: target.to_string(),
                                                    approval_id,
                                                    decision,
                                                },
                                            },
                                        );
                                    }
                                } else if let Some(approval_id) = pending_approval.clone() {
                                    dispatch_ui_command(
                                        &ui_interaction_tx,
                                        HostCommand::Approve {
                                            session_id,
                                            approval_id,
                                            decision,

                                            expected_request: None, acknowledgement: None, edited_input: None,
                                        },
                                    );
                                }
                            }
                            UiAction::ReplaceRecalledPrompt { originals, known_attachment_originals, message_id, text, attachments, delivery } => {
                                if !dispatch_ui_command(&ui_interaction_tx, HostCommand::ReplaceRecalledPrompt {
                                    session_id,
                                    replacement: borg_remote::PromptRecallReplacement {
                                        originals, known_attachment_originals, message_id, text, attachments, delivery,
                                    },
                                }) {
                                    terminal.as_mut().expect("terminal").reject_recall_submission(message_id);
                                }
                            }
                            UiAction::RecallQueuedPrompts { target } => {
                                if let Some(target) = target {
                                    dispatch_ui_command(
                                        &ui_interaction_tx,
                                        HostCommand::Subagent {
                                            session_id,
                                            action: SubagentAction::RecallPrompt {
                                                request_id: Uuid::new_v4(),
                                                target: target.to_string(),
                                                message_id: None,
                                            },
                                        },
                                    );
                                } else {
                                    let ids = terminal.as_ref().expect("terminal").provisional_recall_ids();
                                    if ids.is_empty() {
                                        dispatch_ui_command(&ui_interaction_tx, HostCommand::RecallQueuedPrompt {
                                            session_id, message_id: None,
                                        });
                                    } else {
                                        for message_id in ids {
                                            dispatch_ui_command(&ui_interaction_tx, HostCommand::RecallQueuedPrompt {
                                                session_id, message_id: Some(message_id),
                                            });
                                        }
                                    }
                                }
                            }
                            UiAction::BackgroundAction { target, tool_call_id } => {
                                dispatch_ui_command(&ui_interaction_tx, HostCommand::BackgroundAction { session_id, target: (target != session_id).then_some(target), tool_call_id });
                            }
                            UiAction::StopWatch(watch_id) => {
                                dispatch_ui_command(
                                    &ui_interaction_tx,
                                    HostCommand::StopWatch {
                                        session_id,
                                        watch_id,
                                    },
                                );
                            }
                            UiAction::Broadcast { text } => {
                                dispatch_ui_command(
                                    &ui_interaction_tx,
                                    HostCommand::Broadcast { session_id, text },
                                );
                            }
                            UiAction::BroadcastInstances { text } => {
                                dispatch_ui_command(
                                    &ui_interaction_tx,
                                    HostCommand::BroadcastInstances { session_id, text },
                                );
                            }
                            UiAction::FlushPendingInput { target: Some(target) } => {
                                dispatch_ui_command(
                                    &ui_interaction_tx,
                                    HostCommand::Subagent {
                                        session_id,
                                        action: SubagentAction::FlushPendingInput {
                                            request_id: Uuid::new_v4(),
                                            target: target.to_string(),
                                        },
                                    },
                                );
                            }
                            // Flushing interrupts the turn, so it takes the interrupt's
                            // lane rather than queueing behind prompt admission.
                            UiAction::FlushPendingInput { target: None } => {
                                interrupt.request_pending_input();
                                let command = HostCommand::FlushPendingInput { session_id };
                                let dispatched = if session_access.is_attached() {
                                    let socket = control_socket_path.clone();
                                    let fallback = session_command_tx.clone();
                                    tokio::spawn(async move {
                                        if let Err(error) =
                                            send_local_session_command(&socket, session_id, command.clone())
                                                .await
                                        {
                                            tracing::warn!(%error, "direct pending-input flush failed; retrying through attached actor");
                                            let _ = fallback.send(command).await;
                                        }
                                    });
                                    true
                                } else {
                                    dispatch_host_command_without_blocking(&interrupt_tx, command)
                                };
                                if !dispatched {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice("Could not reach the session actor".to_string());
                                }
                            }
                            UiAction::Rewind {
                                sequence,
                                text,
                                attachments,
                            } => {
                                if pending_revert_sequence.is_some() || revert_fork_task.is_some() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice("A revert is already in progress".to_string());
                                } else if revert_start_mode(session_access, status) == RevertStartMode::ForkNow {
                                    rewind_prompt = Some((text, attachments));
                                    revert_fork_task = Some(spawn_revert_fork(
                                        Arc::clone(&store),
                                        session_id,
                                        sequence,
                                    ));
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice("Creating reverted session…".to_string());
                                } else {
                                    rewind_prompt = Some((text, attachments));
                                    pending_revert_sequence = Some(sequence);
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice("Stopping session before reverting…".to_string());
                                    if !stop_sent {
                                        stop_sent = true;
                                        dispatch_host_command_without_blocking(
                                            &session_command_tx,
                                            HostCommand::Stop { session_id },
                                        );
                                    }
                                }
                            }
                            UiAction::RevertTo { sequence } => {
                                if pending_revert_sequence.is_some() || revert_fork_task.is_some() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice("A revert is already in progress".to_string());
                                } else if revert_start_mode(session_access, status) == RevertStartMode::ForkNow {
                                    rewind_prompt = None;
                                    revert_fork_task = Some(spawn_revert_fork(
                                        Arc::clone(&store),
                                        session_id,
                                        sequence,
                                    ));
                                    terminal.as_mut().expect("terminal").set_notice(
                                        "Creating reverted session…".to_string(),
                                    );
                                } else {
                                    rewind_prompt = None;
                                    pending_revert_sequence = Some(sequence);
                                    terminal.as_mut().expect("terminal").set_notice(
                                        "Stopping session before reverting…".to_string(),
                                    );
                                    if !stop_sent {
                                        stop_sent = true;
                                        dispatch_host_command_without_blocking(
                                            &session_command_tx,
                                            HostCommand::Stop { session_id },
                                        );
                                    }
                                }
                            }
                            UiAction::SetModel(model) => {
                                let active = terminal
                                    .as_ref()
                                    .and_then(BorgTerminal::session_provider)
                                    .unwrap_or(provider);
                                let configured = agent_config.has_configured_model(&model);
                                let target = if configured {
                                    CodingProvider::OpenAiCompatible
                                } else {
                                    CodingProvider::for_model(&model).unwrap_or(active)
                                };
                                let connected = if model.starts_with("opencode-go/") {
                                    borg_provider::credentials::opencode_go_api_key().is_some()
                                } else { provider_connection_ready(target).await };
                                if !configured && !connected {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .connect_provider(target, Some(model));
                                } else {
                                    dispatch_ui_command(
                                        &ui_interaction_tx,
                                        model_selection_command(session_id, terminal.as_ref().and_then(BorgTerminal::focused_child), active, target, model.clone()),
                                    );
                                    terminal.as_mut().expect("terminal").open_effort_picker_for(Some(target), Some(&model));
                                }
                            }
                            UiAction::SetEffort(effort) => {
                                dispatch_ui_command(
                                    &ui_interaction_tx,
                                    configuration_selection_command(
                                        session_id,
                                        terminal.as_ref().and_then(BorgTerminal::focused_child),
                                        SessionConfigAction::SetEffort { effort },
                                    ),
                                );
                            }
                            UiAction::SetPermissionMode(permission_mode) => {
                                dispatch_ui_command(
                                    &ui_interaction_tx,
                                    HostCommand::Configure {
                                        session_id,
                                        action: SessionConfigAction::SetPermissionMode {
                                            permission_mode,
                                        },
                                    },
                                );
                            }
                            UiAction::SetResponseLanguage(language) => {
                                dispatch_ui_command(
                                    &ui_interaction_tx,
                                    HostCommand::Configure {
                                        session_id,
                                        action: SessionConfigAction::SetResponseLanguage { language },
                                    },
                                );
                            }
                            UiAction::SetUiLanguage(language) => {
                                editor_preferences.presentation.ui_language = language;
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_ui_language(language);
                                terminal.set_notice(format!(
                                    "Interface language: {} ({})",
                                    language.name(),
                                    language.code()
                                ));
                                terminal_dirty = true;
                            }
                            UiAction::SetFast(enabled) => {
                                dispatch_ui_command(
                                    &ui_interaction_tx,
                                    configuration_selection_command(
                                        session_id,
                                        terminal.as_ref().and_then(BorgTerminal::focused_child),
                                        SessionConfigAction::SetFast { enabled },
                                    ),
                                );
                            }
                            UiAction::SetUltrafast(enabled) => {
                                dispatch_ui_command(
                                    &ui_interaction_tx,
                                    configuration_selection_command(
                                        session_id,
                                        terminal.as_ref().and_then(BorgTerminal::focused_child),
                                        SessionConfigAction::SetUltrafast { enabled },
                                    ),
                                );
                            }
                            UiAction::SwitchAccount { lane, kind, account } => {
                                let outcome =
                                    borg_provider::subscriptions::activate(lane, kind, &account).await;
                                if outcome.is_ok()
                                    && lane.auth_provider().is_some()
                                    && !matches!(
                                        status,
                                        SessionStatus::Starting
                                            | SessionStatus::Running
                                            | SessionStatus::WaitingForApproval
                                    )
                                {
                                    // Billing may have moved between the subscription
                                    // and a key: drop any retained native process so
                                    // the next turn cannot use the old credentials.
                                    lifecycle_executor.stop_session(session_id).await?;
                                }
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_notice(match outcome {
                                    Ok(()) => format!(
                                        "{} turns now use {account}{}.",
                                        lane.label(),
                                        match kind {
                                            borg_provider::subscriptions::AccountKind::ApiKey => " · pay per use",
                                            borg_provider::subscriptions::AccountKind::Subscription => "",
                                        }
                                    ),
                                    Err(error) => format!(
                                        "Could not switch {} to {account}: {error}",
                                        lane.label()
                                    ),
                                });
                                switch_to_pending_model(terminal, lane, session_id, provider, &ui_interaction_tx).await;
                                terminal_dirty = true;
                            }
                            UiAction::SetAccountStrategy { lane, strategy } => {
                                let notice =
                                    match borg_provider::subscriptions::set_strategy(lane, strategy) {
                                        Ok(()) => format!(
                                            "{} logins switch {}.",
                                            lane.label(),
                                            strategy.label()
                                        ),
                                        Err(error) => format!(
                                            "Could not change {} switching: {error}",
                                            lane.label()
                                        ),
                                    };
                                terminal.as_mut().expect("terminal").set_notice(notice);
                                terminal_dirty = true;
                            }
                            UiAction::RemoveAccount { lane, kind, account } => {
                                let notice = match borg_provider::subscriptions::remove(lane, kind, &account) {
                                    Ok(()) => format!("Removed the {account} {} login.", lane.label()),
                                    Err(error) => format!(
                                        "Could not remove {account} from {}: {error}",
                                        lane.label()
                                    ),
                                };
                                terminal.as_mut().expect("terminal").set_notice(notice);
                                terminal_dirty = true;
                            }
                            UiAction::RedeemBankedReset { lane, account } => {
                                if banked_reset_task.is_some() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice("A banked reset request is already running.".to_string());
                                } else {
                                    banked_reset_task = Some(tokio::spawn(async move {
                                        execute_banked_reset_redemption(lane, account, None).await
                                    }));
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice(format!("Redeeming {} banked reset…", lane.label()));
                                }
                                terminal_dirty = true;
                            }
                            UiAction::AddKeyAccount {
                                lane,
                                kind,
                                account,
                                key,
                            } => {
                                let notice =
                                    match borg_provider::subscriptions::add_key(lane, kind, &account, &key) {
                                        Ok(())
                                            if kind == borg_provider::subscriptions::AccountKind::ApiKey
                                                && lane.has_subscriptions() =>
                                        {
                                            format!(
                                                "{} API key {account} saved. Select it to bill turns per use.",
                                                lane.label()
                                            )
                                        }
                                        Ok(()) => format!(
                                            "{} login {account} connected and selected.",
                                            lane.label()
                                        ),
                                        Err(error) => format!(
                                            "Could not connect {account} to {}: {error}",
                                            lane.label()
                                        ),
                                    };
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_notice(notice);
                                switch_to_pending_model(terminal, lane, session_id, provider, &ui_interaction_tx).await;
                                terminal_dirty = true;
                            }
                            UiAction::ConnectAccount { lane, account } => {
                                if matches!(
                                    status,
                                    SessionStatus::Starting
                                        | SessionStatus::Running
                                        | SessionStatus::WaitingForApproval
                                ) {
                                    terminal.as_mut().expect("terminal").set_notice(
                                        "Interrupt the current turn before connecting a subscription."
                                            .to_string(),
                                    );
                                    terminal_dirty = true;
                                    continue;
                                }
                                let terminal = terminal.as_mut().expect("terminal");
                                if subscription_login.is_some() {
                                    terminal.set_notice("Finish the sign-in that is already running first.".to_string());
                                } else {
                                    let (login, output) = SubscriptionLogin::start(lane, account);
                                            subscription_login = Some(login);
                                            subscription_login_output = Some(output);
                                    terminal.begin_subscription_sign_in(lane);
                                }
                                terminal_dirty = true;
                            }
                            // The sign-in view is the TUI's own.
                            UiAction::ShowSignIn => {}
                            UiAction::SubmitSignInCode(code) => {
                                if let Some(login) = &subscription_login {
                                    let _ = login.codes.send(code);
                                }
                            }
                            UiAction::SetModelFallback(chain) => {
                                let notice = match agent_config_path.as_deref() {
                                    None => "No agent configuration file is in use, so the chain cannot be saved.".to_string(),
                                    Some(path) => {
                                        let expected = agent_config.models.specs();
                                        match crate::agent_config::save_model_fallback(path, &expected, &chain) {
                                            Ok(config) => {
                                                agent_config = config;
                                                agent_config_signature = agent_config_file_signature(
                                                    agent_config_path.as_deref(),
                                                );
                                                let terminal = terminal.as_mut().expect("terminal");
                                                terminal.set_model_fallback(
                                                    agent_config.models.specs(),
                                                    agent_config.models.is_flat(),
                                                );
                                                format!(
                                                    "Fallback chain saved ({} routes) · sessions started after this use it",
                                                    agent_config.models.specs().len()
                                                )
                                            }
                                            Err(error) => format!("Could not save the fallback chain: {error:#}"),
                                        }
                                    }
                                };
                                terminal.as_mut().expect("terminal").set_notice(notice);
                                terminal_dirty = true;
                            }
                            UiAction::SetPinnedModels(pinned) => {
                                editor_preferences.models.pinned = pinned.clone();
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                terminal
                                    .as_mut()
                                    .expect("terminal")
                                    .set_pinned_models(pinned.clone());
                                let notice = if pinned.is_empty() {
                                    "No pinned models.".to_string()
                                } else {
                                    format!("Pinned models: {}", pinned.join(", "))
                                };
                                terminal.as_mut().expect("terminal").set_notice(notice);
                                terminal_dirty = true;
                            }
                            UiAction::Notice(message) => {
                                terminal.as_mut().expect("terminal").set_notice(message);
                                terminal_dirty = true;
                            }
                            UiAction::SetRefreshRate(fps) => {
                                tui_fps = fps.clamp(MIN_TUI_FPS, MAX_TUI_FPS);
                                terminal.as_mut().expect("terminal").set_refresh_rate(tui_fps);
                                render_frame_interval = tui_frame_interval(tui_fps);
                                render_tick = tui_render_interval(render_frame_interval);
                                interaction_tick = tui_render_interval(tui_frame_interval(tui_fps));
                                editor_preferences.presentation.refresh_rate_fps =
                                    u16::try_from(tui_fps).expect("bounded refresh rate fits u16");
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                terminal
                                    .as_mut()
                                    .expect("terminal")
                                    .set_notice(format!("Refresh rate set to {tui_fps} FPS"));
                            }
                            UiAction::SetPreventSleep { enabled, lid } => {
                                prevent_sleep = enabled;
                                prevent_lid_sleep = lid;
                                terminal.as_mut().expect("terminal").set_prevent_sleep(enabled, lid);
                                sleep_inhibitor.set_enabled(enabled);
                                sleep_inhibitor.set_lid_enabled(lid);
                                editor_preferences.interaction.prevent_sleep = enabled;
                                editor_preferences.interaction.prevent_lid_sleep = lid;
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                if enabled
                                    && lid
                                    && sleep_inhibitor.lid_status() == LidSleepStatus::NeedsAuthorization
                                {
                                    // An explicit choice re-opens the prompt even after
                                    // an earlier "never ask again".
                                    terminal.open_lid_sleep_authorization_picker();
                                } else {
                                    terminal.set_notice(sleep_setting_notice(
                                        enabled,
                                        lid,
                                        sleep_inhibitor.lid_status(),
                                    ));
                                }
                            }
                            UiAction::LidSleepAuthorization(choice) => {
                                use borg_tui::LidSleepAuthorizationChoice;
                                let terminal = terminal.as_mut().expect("terminal");
                                match choice {
                                    LidSleepAuthorizationChoice::Authorize => {
                                        if lid_sleep_auth_task.is_none() {
                                            lid_sleep_auth_task = Some(tokio::task::spawn_blocking(
                                                authorize_lid_sleep,
                                            ));
                                        }
                                        terminal.set_notice(
                                            "Approve the macOS prompt (Touch ID or password) to finish setup",
                                        );
                                    }
                                    LidSleepAuthorizationChoice::NotNow => {
                                        terminal.set_notice(
                                            "Keeping the Mac awake for idle sleep only this session · /sleep to set up lid-close later",
                                        );
                                    }
                                    LidSleepAuthorizationChoice::Never => {
                                        editor_preferences.interaction.lid_sleep_setup =
                                            LidSleepSetup::Declined;
                                        prevent_lid_sleep = false;
                                        terminal.set_prevent_sleep(prevent_sleep, false);
                                        sleep_inhibitor.set_lid_enabled(false);
                                        editor_preferences.interaction.prevent_lid_sleep = false;
                                        dispatch_editor_preferences_save(
                                            &editor_preferences_tx,
                                            &editor_preferences,
                                        );
                                        terminal.set_notice(
                                            "Lid-close sleep prevention off · /sleep to change",
                                        );
                                    }
                                }
                            }
                            UiAction::SetSteerActive(enabled) => {
                                steer_active_turn = enabled;
                                editor_preferences.interaction.active_messages = if enabled {
                                    ActiveMessageBehavior::Steer
                                } else {
                                    ActiveMessageBehavior::Queue
                                };
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_active_message_behavior(enabled);
                                terminal.set_notice(format!(
                                    "Messages sent while Borg works: {}",
                                    if enabled {
                                        "send now and redirect the current turn"
                                    } else {
                                        "send after the current turn finishes"
                                    }
                                ));
                            }
                            UiAction::SetDiffExpansion(policy) => {
                                editor_preferences.presentation.diff_expansion = Some(policy);
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_diff_expansion(policy);
                                terminal.set_notice(format!(
                                    "Edit diff display: {}",
                                    diff_expansion_label(policy)
                                ));
                            }
                            UiAction::SetAutoExpandThinking(enabled) => {
                                editor_preferences.presentation.auto_expand_thinking = enabled;
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_auto_expand_thinking(enabled);
                                terminal.set_notice(format!(
                                    "Auto-expand thinking while it streams: {}",
                                    if enabled { "on" } else { "off" }
                                ));
                            }
                            UiAction::SetAutoExpandTools(enabled) => {
                                editor_preferences.presentation.auto_expand_tools = enabled;
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_auto_expand_tools(enabled);
                                terminal.set_notice(format!(
                                    "Auto-expand other tool details: {}",
                                    if enabled { "on" } else { "off" }
                                ));
                            }
                            UiAction::SetToolClickBehavior(behavior) => {
                                editor_preferences.presentation.tool_click_behavior = behavior;
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_tool_click_behavior(behavior);
                                terminal.set_notice(format!(
                                    "Tool clicks open {}",
                                    tool_click_behavior_label(behavior)
                                ));
                            }
                            UiAction::SetResponseStreaming(streaming) => {
                                apply_response_streaming(
                                    streaming,
                                    &mut editor_preferences,
                                    &editor_preferences_tx,
                                    terminal.as_mut().expect("terminal"),
                                );
                            }
                            UiAction::SetActionDescriptors(enabled) => {
                                editor_preferences.presentation.action_descriptors = enabled;
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_action_descriptors(enabled);
                                terminal.set_notice(format!(
                                    "Action descriptors: {}",
                                    if enabled { "on" } else { "off" }
                                ));
                            }
                            UiAction::SetWrapActionRows(enabled) => {
                                editor_preferences.presentation.wrap_action_rows = enabled;
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_wrap_action_rows(enabled);
                                terminal.set_notice(format!(
                                    "Wrap action rows: {}",
                                    if enabled { "on" } else { "off" }
                                ));
                            }
                            UiAction::SetShowActionDoneAt(enabled) => {
                                editor_preferences.presentation.show_action_done_at = enabled;
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_show_action_done_at(enabled);
                                terminal.set_notice(format!(
                                    "Action group completion times: {}",
                                    if enabled { "on" } else { "off" }
                                ));
                            }
                            UiAction::SetComposerCursorStyle(style) => {
                                editor_preferences.presentation.composer_cursor_style = style;
                                dispatch_editor_preferences_save(&editor_preferences_tx, &editor_preferences);
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_composer_cursor_style(style);
                                terminal.set_notice(format!("Composer cursor: {}", composer_cursor_label(style)));
                            }
                            UiAction::SetRunningSweeps(enabled) => {
                                editor_preferences.presentation.running_sweeps = enabled;
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_running_sweeps(enabled);
                                terminal.set_notice(format!(
                                    "Running sweep animations: {}",
                                    if enabled { "on" } else { "off" }
                                ));
                            }
                            UiAction::SetCompletionNotifications(policy) => {
                                editor_preferences.interaction.completion_notifications = policy;
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_completion_alerts(
                                    policy,
                                    editor_preferences.interaction.completion_sound,
                                );
                                terminal.set_notice(format!(
                                    "Completion notifications: {}",
                                    completion_alert_policy_name(policy)
                                ));
                            }
                            UiAction::SaveCustomProvider { original, id, provider, key_changed } => {
                                let result = agent_config_path.as_deref().context("No agent configuration path is available")
                                    .and_then(|path| crate::agent_config::save_custom_provider(path, original.as_ref(), Some((&id, &provider))))
                                    .and_then(|next| {
                                        if key_changed {
                                            borg_provider::credentials::clear_named_provider_api_key(&id)?;
                                            borg_provider::key_accounts::forget_custom(&id)?;
                                        }
                                        if let Some((old_id, _)) = &original && old_id != &id {
                                            if !key_changed {
                                                if let Some(key) = borg_provider::credentials::named_provider_api_key(old_id) { borg_provider::credentials::store_named_provider_api_key(&id, &key)?; }
                                                borg_provider::key_accounts::rename_custom(old_id, &id)?;
                                            }
                                            borg_provider::credentials::clear_named_provider_api_key(old_id)?;
                                            borg_provider::key_accounts::forget_custom(old_id)?;
                                        }
                                        Ok(next)
                                    });
                                let terminal = terminal.as_mut().expect("terminal");
                                match result {
                                    Ok(next) => {
                                        agent_config = next;
                                        live_extension_executor.replace_configured_model_gateways(agent_config.configured_model_gateways());
                                        agent_config_signature = agent_config_file_signature(agent_config_path.as_deref());
                                        terminal.set_custom_providers(agent_config.providers.clone());
                                        terminal.set_model_fallback(
                                            agent_config.models.specs(),
                                            agent_config.models.is_flat(),
                                        );
                                        terminal.set_configured_model_entries(agent_config.configured_model_entries());
                                        terminal.set_commit_model_gateways(agent_config.configured_model_gateways());
                                        terminal.custom_provider_save_result(None);
                                        terminal.set_notice(format!("Provider {id} saved · available in model pickers · chat model unchanged"));
                                    }
                                    Err(error) => terminal.custom_provider_save_result(Some(error.to_string())),
                                }
                            }
                            UiAction::SwitchCustomKey { provider: id, account } => {
                                let outcome = borg_provider::key_accounts::activate(borg_provider::KeyStore::Custom(id.clone()), &account).map(|_| ());
                                live_extension_executor.replace_configured_model_gateways(agent_config.configured_model_gateways());
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_commit_model_gateways(agent_config.configured_model_gateways());
                                terminal.set_notice(match outcome {
                                    Ok(()) => format!("{id} turns now use the {account} key."),
                                    Err(error) => format!("Could not switch {id} to {account}: {error}"),
                                });
                            }
                            UiAction::RemoveCustomKey { provider: id, account } => {
                                let outcome = borg_provider::key_accounts::remove(borg_provider::KeyStore::Custom(id.clone()), &account);
                                live_extension_executor.replace_configured_model_gateways(agent_config.configured_model_gateways());
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_commit_model_gateways(agent_config.configured_model_gateways());
                                terminal.set_notice(match outcome {
                                    Ok(()) => format!("Removed the {account} key from {id}."),
                                    Err(error) => format!("Could not remove {account} from {id}: {error}"),
                                });
                            }
                            UiAction::AddCustomKey { provider: id, account, key } => {
                                let outcome = borg_provider::key_accounts::register(borg_provider::KeyStore::Custom(id.clone()), &account, &key).map(|_| ());
                                live_extension_executor.replace_configured_model_gateways(agent_config.configured_model_gateways());
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_commit_model_gateways(agent_config.configured_model_gateways());
                                terminal.set_notice(match outcome {
                                    Ok(()) => format!("{id} key {account} saved and selected."),
                                    Err(error) => format!("Could not save {account} for {id}: {error}"),
                                });
                            }
                            UiAction::DeleteCustomProvider { id, expected } => {
                                let original = (id.clone(), expected);
                                let result = agent_config_path.as_deref().context("No agent configuration path is available")
                                    .and_then(|path| crate::agent_config::save_custom_provider(path, Some(&original), None))
                                    .and_then(|next| {
                                        borg_provider::credentials::clear_named_provider_api_key(&id)?;
                                        borg_provider::key_accounts::forget_custom(&id)?;
                                        Ok(next)
                                    });
                                let terminal = terminal.as_mut().expect("terminal");
                                match result {
                                    Ok(next) => {
                                        agent_config = next;
                                        live_extension_executor.replace_configured_model_gateways(agent_config.configured_model_gateways());
                                        agent_config_signature = agent_config_file_signature(agent_config_path.as_deref());
                                        terminal.set_custom_providers(agent_config.providers.clone());
                                        terminal.set_configured_model_entries(agent_config.configured_model_entries());
                                        terminal.set_commit_model_gateways(agent_config.configured_model_gateways());
                                        terminal.custom_provider_save_result(None);
                                        terminal.set_notice(format!("Provider {id} removed"));
                                    }
                                    Err(error) => terminal.custom_provider_save_result(Some(error.to_string())),
                                }
                            }
                            UiAction::SetHelperEffort(kind, effort) => {
                                let terminal = terminal.as_mut().expect("terminal");
                                let spec = format!("{}@{effort}", terminal.helper_model_id(kind));
                                *editor_preferences.interaction.helper_model_mut(kind) = Some(spec);
                                dispatch_editor_preferences_save(&editor_preferences_tx, &editor_preferences);
                                terminal.set_helper_preferences(&editor_preferences.interaction);
                            }
                            UiAction::SetHelperModel(kind, spec) => {
                                *editor_preferences.interaction.helper_model_mut(kind) = Some(spec.clone());
                                dispatch_editor_preferences_save(&editor_preferences_tx, &editor_preferences);
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_helper_preferences(&editor_preferences.interaction);
                                terminal.set_notice(if kind == borg_ui::preferences::HelperKind::Title {
                                    format!("{}: {spec} · applies to new threads", kind.label())
                                } else {
                                    format!("{}: {spec}", kind.label())
                                });
                            }
                            UiAction::SetThreadTitles(scope) => {
                                editor_preferences.interaction.thread_titles = scope;
                                dispatch_editor_preferences_save(&editor_preferences_tx, &editor_preferences);
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_helper_preferences(&editor_preferences.interaction);
                                terminal.set_notice(format!(
                                    "Thread titles: {} · applies to new threads",
                                    match scope {
                                        borg_remote::ThreadTitleScope::Off => "off",
                                        borg_remote::ThreadTitleScope::SameProvider => "same provider",
                                        borg_remote::ThreadTitleScope::AllProviders => "all providers",
                                    }
                                ));
                            }
                            UiAction::SetHorizontalMargin(value) => {
                                editor_preferences.layout.horizontal_margin = value;
                                dispatch_editor_preferences_save(&editor_preferences_tx, &editor_preferences);
                                terminal.as_mut().expect("terminal").set_layout_preferences(&editor_preferences.layout);
                            }
                            UiAction::SetComposerMaxHeight(value) => {
                                editor_preferences.layout.composer_max_height = value;
                                dispatch_editor_preferences_save(&editor_preferences_tx, &editor_preferences);
                                terminal.as_mut().expect("terminal").set_layout_preferences(&editor_preferences.layout);
                            }
                            UiAction::SetShowFooter(value) => {
                                editor_preferences.layout.show_footer = value;
                                dispatch_editor_preferences_save(&editor_preferences_tx, &editor_preferences);
                                terminal.as_mut().expect("terminal").set_layout_preferences(&editor_preferences.layout);
                            }
                            UiAction::SetRecentDirectoryLimit(value) => {
                                editor_preferences.layout.recent_directory_limit = value;
                                dispatch_editor_preferences_save(&editor_preferences_tx, &editor_preferences);
                                terminal.as_mut().expect("terminal").set_layout_preferences(&editor_preferences.layout);
                            }
                            UiAction::SetKeyHints(enabled) => {
                                editor_preferences.interaction.key_hints = enabled;
                                dispatch_editor_preferences_save(&editor_preferences_tx, &editor_preferences);
                                terminal.as_mut().expect("terminal").set_key_hints(enabled);
                            }
                            UiAction::UpdateCaptureSetting(change) => {
                                apply_capture_setting_change(
                                    &mut editor_preferences.capture,
                                    change,
                                );
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                terminal
                                    .as_mut()
                                    .expect("terminal")
                                    .set_capture_preferences(&editor_preferences.capture);
                            }
                            UiAction::SetAutoCopySelection(enabled) => {
                                editor_preferences.interaction.auto_copy_selection = enabled;
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_auto_copy_selection(enabled);
                                terminal.set_notice(format!(
                                    "Auto-copy mouse selections: {}",
                                    if enabled { "on" } else { "off" }
                                ));
                            }
                            UiAction::SetCompletionSound(policy) => {
                                editor_preferences.interaction.completion_sound = policy;
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_completion_alerts(
                                    editor_preferences.interaction.completion_notifications,
                                    policy,
                                );
                                terminal.set_notice(format!(
                                    "Completion sound: {}",
                                    completion_alert_policy_name(policy)
                                ));
                            }
                            UiAction::SetIconStyle(style) => {
                                editor_preferences.presentation.icons = Some(style);
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_icon_style(style);
                                terminal.set_notice(format!(
                                    "Icons: {}",
                                    match style {
                                        IconStyle::NerdFont => "Nerd Font",
                                        IconStyle::Unicode => "Unicode",
                                    }
                                ));
                            }
                            UiAction::EnableDictation {
                                model,
                                accelerator,
                                icon,
                                record,
                            } => {
                                editor_preferences.interaction.dictation_enabled = true;
                                editor_preferences.presentation.dictation_model = Some(model.clone());
                                editor_preferences.presentation.dictation_accelerator =
                                    Some(accelerator.clone());
                                editor_preferences.presentation.icons = Some(icon);
                                dispatch_editor_preferences_save(
                                    &editor_preferences_tx,
                                    &editor_preferences,
                                );
                                // Rebuild from the just-saved preferences and drop any
                                // backend prepared for a previous model/accelerator so
                                // the next start pulls the chosen ones.
                                dictation_config = dictation_config_with_preferences(&editor_preferences);
                                dictation_backend = None;
                                let model_mib = DictationModelId::from_id(&model)
                                    .unwrap_or(DictationModelId::DEFAULT)
                                    .download_mib();
                                let terminal = terminal.as_mut().expect("terminal");
                                terminal.set_icon_style(icon);
                                terminal.set_dictation_settings(true, Some(model));
                                if !record {
                                    terminal.set_notice("Dictation settings saved · use the microphone button to record".to_string());
                                } else if dictation_task.is_none()
                                    && dictation_setup_task.is_none()
                                    && dictation_start_task.is_none()
                                {
                                    terminal.set_dictation_state(DictationState::Installing);
                                    if dictation_config.requires_setup() {
                                        terminal.set_notice(format!(
                                            "Dictation enabled · preparing the model (~{model_mib} MB) · allow microphone access when your OS asks"
                                        ));
                                        let config = dictation_config.clone();
                                        dictation_setup_task =
                                            Some(tokio::spawn(
                                                async move { ensure_backend(config).await },
                                            ));
                                    } else {
                                        terminal.set_notice(
                                            "Dictation enabled · starting microphone · allow access when your OS asks".to_string(),
                                        );
                                        dictation_start_task =
                                            Some(spawn_dictation_start(dictation_config.clone()));
                                    }
                                } else {
                                    terminal.set_notice(
                                        "Dictation enabled · press the dictation key to start recording"
                                            .to_string(),
                                    );
                                }
                            }
                            UiAction::ToggleDictation => {
                                if dictation_task.is_some()
                                    || dictation_setup_task.is_some()
                                    || dictation_start_task.is_some()
                                {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice("Dictation is still preparing or transcribing".to_string());
                                } else if let Some(recorder) = dictation_recorder.take() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_dictation_state(DictationState::Transcribing);
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice("Processing local dictation…".to_string());
                                    let config = dictation_backend
                                        .as_ref()
                                        .map(LocalDictationBackend::config)
                                        .unwrap_or_else(|| dictation_config.clone());
                                    dictation_task = Some(tokio::spawn(async move {
                                        recorder.finish_and_transcribe(config).await
                                    }));
                                } else if dictation_backend.is_none() && dictation_config.requires_setup() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_dictation_state(DictationState::Installing);
                                    terminal.as_mut().expect("terminal").set_notice(if parakeet_is_installed(&dictation_config) {
                                        "Starting local dictation".to_string()
                                    } else if dictation_config.uses_bundled_model() {
                                        "Preparing local dictation · the default model downloads about 609 MiB"
                                            .to_string()
                                    } else {
                                        "Preparing local dictation runtime".to_string()
                                    });
                                    let config = dictation_config.clone();
                                    dictation_setup_task = Some(tokio::spawn(async move {
                                        ensure_backend(config).await
                                    }));
                                } else {
                                    let config = dictation_backend
                                        .as_ref()
                                        .map(LocalDictationBackend::config)
                                        .unwrap_or_else(|| dictation_config.clone());
                                    let terminal = terminal.as_mut().expect("terminal");
                                    terminal.set_dictation_state(DictationState::Installing);
                                    terminal.set_notice("Starting local microphone…".to_string());
                                    dictation_start_task = Some(spawn_dictation_start(config));
                                }
                            }
                            UiAction::TerminalIo(request) => {
                                if !terminal_io_tx.send(request) {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice("Could not start terminal I/O".to_string());
                                }
                            }
                            UiAction::LoadPayloads(payloads) => {
                                if payload_hydration_tx.send(payloads).is_err() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice("Could not load tool output".to_string());
                                }
                            }
                            UiAction::Interrupt { target } => {
                                tracing::info!(%session_id, target = ?target, "tui interrupt handled");
                                let dispatch_started = std::time::Instant::now();
                                let dispatched = if let Some(target) = target {
                                    dispatch_host_command_without_blocking(
                                        &session_command_tx,
                                        HostCommand::Subagent {
                                            session_id,
                                            action: SubagentAction::Interrupt {
                                                request_id: Uuid::new_v4(),
                                                target: target.to_string(),
                                            },
                                        },
                                    )
                                } else if matches!(
                                    status,
                                    SessionStatus::Starting
                                        | SessionStatus::Running
                                        | SessionStatus::WaitingForApproval
                                ) {
                                    if session_access.is_attached() {
                                        let socket = control_socket_path.clone();
                                        let fallback = session_command_tx.clone();
                                        let interrupt = interrupt.clone();
                                        let supports_fast_interrupt = !stale_local_owner;
                                        tokio::spawn(async move {
                                            let started = std::time::Instant::now();
                                            if let Err(error) = send_local_session_command(
                                                &socket, session_id, HostCommand::Interrupt { session_id },
                                            ).await {
                                                tracing::warn!(%error, "direct viewer interrupt failed; retrying through attached actor");
                                                let _ = fallback.send(HostCommand::Interrupt { session_id }).await;
                                            } else if supports_fast_interrupt {
                                                interrupt.request();
                                            }
                                            tracing::info!(%session_id, elapsed_ms = started.elapsed().as_millis(), "tui interrupt forwarded");
                                        });
                                        true
                                    } else {
                                        interrupt.request();
                                        dispatch_host_command_without_blocking(
                                            &interrupt_tx,
                                            HostCommand::Interrupt { session_id },
                                        )
                                    }
                                } else {
                                    true
                                };
                                tracing::info!(%session_id, dispatched, dispatch_ms = dispatch_started.elapsed().as_millis(), "tui interrupt dispatched");
                                if !dispatched {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice("Could not reach the session actor".to_string());
                                }
                            }
                            UiAction::ForceQuit => {
                                force_quit(
                                    &mut terminal,
                                    &crash_context.tui_active,
                                    (!args.ephemeral).then_some(session_id),
                                );
                            }
                            UiAction::Quit => {
                                user_requested_exit = true;
                                if owner_shutdown_should_handoff_to_viewer(
                                    session_access,
                                    status,
                                    local_prompt_submission_pending(
                                        &pending_prompt_ids,
                                        &local_prompt_admissions,
                                    ),
                                    !working_subagents.is_empty(),
                                    control_server.as_ref(),
                                ) {
                                    handoff_on_safe_boundary = true;
                                    detached_from_terminal = true;
                                    shutdown_terminal(&mut terminal, &crash_context.tui_active).await;
                                } else {
                                    stop_sent = true;
                                    shutdown_terminal(&mut terminal, &crash_context.tui_active).await;
                                    dispatch_host_command_without_blocking(
                                        &session_command_tx,
                                        HostCommand::Stop { session_id },
                                    );
                                }
                            }
                            UiAction::Queue {
                                target,
                                message_id,
                                text,
                                attachments,
                            } => {
                                let text = normalize_consultation_command(&text);
                                if let Some(prompt) = director_prompt_command(&text) {
                                    let terminal = terminal.as_mut().expect("terminal");
                                    terminal.discard_pending_prompt(target, message_id);
                                    match prompt {
                                        Ok(prompt) => {
                                            terminal.focus_director();
                                            let director_target = terminal.director_target();
                                            terminal.project_pending_prompt(
                                                director_target,
                                                message_id,
                                                prompt.clone(),
                                                PromptDelivery::Queue,
                                            );
                                            terminal.set_notice("Queued message for director".to_string());
                                            let command = director_prompt_host_command(
                                                session_id,
                                                director_target,
                                                message_id,
                                                prompt.clone(),
                                                attachments.clone(),
                                                PromptDelivery::Queue,
                                            );
                                            let submission = UiPromptSubmission {
                                                journal_session_id: director_target.unwrap_or(session_id),
                                                target: director_target,
                                                message_id,
                                                rejected_text: format!("/director {prompt}"),
                                                text: prompt,
                                                attachments,
                                                delivery: PromptDelivery::Queue,
                                                command: Some(command),
                                                kind: PromptSubmissionKind::Queue,
                                                started_idle_turn: false,
                                            };
                                            if let Err(submission) = dispatch_ui_prompt(
                                                &ui_interaction_tx,
                                                &mut pending_prompt_ids,
                                                submission,
                                            ) {
                                                terminal.reject_optimistic_prompt(
                                                    director_target,
                                                    submission.message_id,
                                                    submission.rejected_text,
                                                    submission.attachments,
                                                );
                                                terminal.set_notice(
                                                    "Could not queue the prompt for durable storage"
                                                        .to_string(),
                                                );
                                                interaction_dirty = true;
                                                terminal_dirty = true;
                                                continue;
                                            }
                                            interaction_dirty = true;
                                            terminal_dirty = true;
                                        }
                                        Err(error) => {
                                            terminal.restore_composer(text, attachments);
                                            terminal.set_notice(error.to_string());
                                        }
                                    }
                                    continue;
                                }
                                if let Some(command) = persistent_sidecar_command(&text) {
                                    let terminal = terminal.as_mut().expect("terminal");
                                    terminal.discard_pending_prompt(target, message_id);
                                    match command {
                                        Ok((sidecar, intent)) => {
                                            terminal.request_sidecar_focus(sidecar.task_name());
                                            terminal.set_notice(sidecar_notice(sidecar, &intent));
                                            for command in persistent_sidecar_commands(
                                                session_id,
                                                sidecar,
                                                &intent,
                                                message_id,
                                                &attachments,
                                                PromptDelivery::Queue,
                                            ) {
                                                dispatch_ui_command(&ui_interaction_tx, command);
                                            }
                                        }
                                        Err(error) => {
                                            terminal.restore_composer(text, attachments);
                                            terminal.set_notice(error.to_string());
                                        }
                                    }
                                    continue;
                                }
                                let command = target.map_or_else(
                                    || HostCommand::Prompt {
                                        session_id,
                                        message_id,
                                        text: text.clone(),
                                        attachments: attachments.clone(),
                                        output_schema: None,
                                        delivery: PromptDelivery::Queue,
                                    },
                                    |target| HostCommand::Subagent {
                                        session_id,
                                        action: SubagentAction::Prompt {
                                            request_id: Uuid::new_v4(),
                                            target: target.to_string(),
                                            message_id,
                                            text: text.clone(),
                                            attachments: attachments.clone(),
                                            delivery: PromptDelivery::Queue,
                                        },
                                    },
                                );
                                let submission = UiPromptSubmission {
                                    journal_session_id: target.unwrap_or(session_id),
                                    target,
                                    message_id,
                                    rejected_text: text.clone(),
                                    text,
                                    attachments,
                                    delivery: PromptDelivery::Queue,
                                    command: Some(command),
                                    kind: PromptSubmissionKind::Queue,
                                    started_idle_turn: false,
                                };
                                if let Err(submission) = dispatch_ui_prompt(
                                    &ui_interaction_tx,
                                    &mut pending_prompt_ids,
                                    submission,
                                ) {
                                    let terminal = terminal.as_mut().expect("terminal");
                                    terminal.reject_optimistic_prompt(
                                        submission.target,
                                        submission.message_id,
                                        submission.rejected_text,
                                        submission.attachments,
                                    );
                                    terminal.set_notice(
                                        "Could not queue the prompt for durable storage".to_string(),
                                    );
                                    interaction_dirty = true;
                                    terminal_dirty = true;
                                    continue;
                                }
                            }
                            UiAction::RespondToPrivateInput { source_session_id, interaction_id, expected_request, answer } => {
                                let text = answer.into_text();
                                if let Some((expected, kind, payload)) = pending_provider_interaction.as_ref()
                                    && source_session_id == session_id && expected == &interaction_id && provider_interaction_payload_contains_secret(payload) {
                                    match provider_interaction_response(kind, payload, &text) {
                                        Ok(response) => { dispatch_ui_command(&ui_interaction_tx, HostCommand::RespondToProviderInteraction {
                                            session_id, interaction_id, response, expected_request, acknowledgement: None,
                                        }); },
                                        Err(_) => terminal.as_mut().expect("terminal").set_notice("Private input was not sent; re-enter it for the active request"),
                                    }
                                } else {
                                    terminal.as_mut().expect("terminal").set_notice("Private input request expired or changed; value was not sent");
                                }
                                continue;
                            }
                            UiAction::Submit {
                                target,
                                text,
                                attachments,
                            } => {
                                if let Some((interaction_id, kind, payload)) =
                                    pending_provider_interaction.clone()
                                    && target.is_none()
                                {
                                    if provider_interaction_payload_contains_secret(&payload) {
                                        let terminal = terminal.as_mut().expect("terminal");
                                        terminal.restore_composer(text, attachments);
                                        terminal.set_notice("Private request arrived; your ordinary prompt was retained as a draft");
                                        continue;
                                    }
                                    if !attachments.is_empty() {
                                        terminal.as_mut().expect("terminal").restore_composer(
                                            text,
                                            attachments,
                                        );
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Provider input responses cannot include attachments"
                                                .to_string(),
                                        );
                                        continue;
                                    }
                                    match provider_interaction_response(&kind, &payload, text.trim()) {
                                        Ok(response) => {
                                            dispatch_ui_command(
                                                &ui_interaction_tx,
                                                HostCommand::RespondToProviderInteraction {
                                                    session_id,
                                                    interaction_id,
                                                    response,

                                                    expected_request: None, acknowledgement: None,
                                                },
                                            );
                                        }
                                        Err(error) => {
                                            terminal
                                                .as_mut()
                                                .expect("terminal")
                                                .restore_composer(text, Vec::new());
                                            terminal
                                                .as_mut()
                                                .expect("terminal")
                                                .set_notice(error.to_string());
                                        }
                                    }
                                    continue;
                                }
                                let text = normalize_consultation_command(&text);
                                if let Some(prompt) = director_prompt_command(&text) {
                                    let terminal = terminal.as_mut().expect("terminal");
                                    match prompt {
                                        Ok(prompt) => {
                                            terminal.focus_director();
                                            let director_target = terminal.director_target();
                                            let active = director_target.is_some() || matches!(
                                                status,
                                                SessionStatus::Starting
                                                    | SessionStatus::Running
                                                    | SessionStatus::WaitingForApproval
                                            );
                                            let delivery = director_prompt_delivery(
                                                active,
                                                provider,
                                                steer_active_turn,
                                                current_model.as_deref(),
                                            );
                                            let message_id = Uuid::new_v4();
                                            if active {
                                                terminal.project_pending_prompt(
                                                    director_target,
                                                    message_id,
                                                    prompt.clone(),
                                                    delivery,
                                                );
                                            } else {
                                                terminal.project_submitted_prompt(
                                                    message_id,
                                                    prompt.clone(),
                                                    attachments.clone(),
                                                    delivery,
                                                );
                                                status = SessionStatus::Starting;
                                                sleep_inhibitor.set_turn_active(true);
                                            }
                                            terminal.set_notice("Sending to director".to_string());
                                            let command = director_prompt_host_command(
                                                session_id,
                                                director_target,
                                                message_id,
                                                prompt.clone(),
                                                attachments.clone(),
                                                delivery,
                                            );
                                            let submission = UiPromptSubmission {
                                                journal_session_id: director_target.unwrap_or(session_id),
                                                target: director_target,
                                                message_id,
                                                rejected_text: format!("/director {prompt}"),
                                                text: prompt,
                                                attachments,
                                                delivery,
                                                command: Some(command),
                                                kind: PromptSubmissionKind::Send,
                                                started_idle_turn: !active,
                                            };
                                            if let Err(submission) = dispatch_ui_prompt(
                                                &ui_interaction_tx,
                                                &mut pending_prompt_ids,
                                                submission,
                                            ) {
                                                terminal.reject_optimistic_prompt(
                                                    director_target,
                                                    submission.message_id,
                                                    submission.rejected_text,
                                                    submission.attachments,
                                                );
                                                terminal.set_notice(
                                                    "Could not queue the prompt for durable storage"
                                                        .to_string(),
                                                );
                                                if !active {
                                                    status = SessionStatus::Ready;
                                                    sleep_inhibitor.set_turn_active(false);
                                                }
                                                interaction_dirty = true;
                                                terminal_dirty = true;
                                                continue;
                                            }
                                            interaction_dirty = true;
                                            terminal_dirty = true;
                                        }
                                        Err(error) => {
                                            terminal.restore_composer(text, attachments);
                                            terminal.set_notice(error.to_string());
                                        }
                                    }
                                    continue;
                                }
                                if let Some(command) = persistent_sidecar_command(&text) {
                                    let terminal = terminal.as_mut().expect("terminal");
                                    match command {
                                        Ok((sidecar, intent)) => {
                                            terminal.request_sidecar_focus(sidecar.task_name());
                                            terminal.set_notice(sidecar_notice(sidecar, &intent));
                                            for command in persistent_sidecar_commands(
                                                session_id,
                                                sidecar,
                                                &intent,
                                                Uuid::new_v4(),
                                                &attachments,
                                                PromptDelivery::Steer,
                                            ) {
                                                dispatch_ui_command(&ui_interaction_tx, command);
                                            }
                                        }
                                        Err(error) => {
                                            terminal.restore_composer(text, attachments);
                                            terminal.set_notice(error.to_string());
                                        }
                                    }
                                    continue;
                                }
                                let expanded = agent_config.expand_command(text.trim());
                                let expanded = normalize_consultation_command(&expanded);
                                let line = expanded.trim();
                                match extension_command_request(
                                    line,
                                    &extension_catalog.api_snapshot().commands,
                                ) {
                                    Ok(Some((command, arguments))) if attachments.is_empty() => {
                                        let invocation_id = Uuid::new_v4();
                                        let notice = format!("Running {line}");
                                        if dispatch_ui_command(
                                            &ui_interaction_tx,
                                            HostCommand::ExtensionCommand {
                                                session_id,
                                                invocation_id,
                                                command,
                                                arguments,
                                            },
                                        )
                                        {
                                            terminal.as_mut().expect("terminal").set_notice(notice);
                                        } else {
                                            terminal
                                                .as_mut()
                                                .expect("terminal")
                                                .set_notice("Extension command could not reach the session actor");
                                        }
                                        continue;
                                    }
                                    Ok(Some(_)) => {
                                        terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_notice("Extension commands do not accept attachments");
                                        continue;
                                    }
                                    Err(error) => {
                                        terminal.as_mut().expect("terminal").set_notice(error.to_string());
                                        continue;
                                    }
                                    Ok(None) => {}
                                }
                                if line == "/model" && attachments.is_empty() {
                                    terminal.as_mut().expect("terminal").open_model_picker();
                                } else if line == "/effort" && attachments.is_empty() {
                                    terminal.as_mut().expect("terminal").open_effort_picker();
                                } else if line == "/language" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_language_picker();
                                } else if line == "/ui-language" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_ui_language_picker();
                                } else if line == "/fast" && attachments.is_empty() {
                                    terminal.as_mut().expect("terminal").open_fast_picker();
                                } else if line == "/refresh" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_refresh_rate_picker(tui_fps);
                                } else if line == "/sleep" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_prevent_sleep_picker(prevent_sleep, prevent_lid_sleep);
                                } else if line == "/expand-edits" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_auto_expand_edits_picker();
                                } else if line == "/expand-thinking" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_auto_expand_thinking_picker();
                                } else if line == "/expand-tools" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_auto_expand_tools_picker();
                                } else if line == "/tool-click" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_tool_click_behavior_picker();
                                } else if line == "/streaming" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_response_streaming_picker();
                                } else if let Some(value) = line.strip_prefix("/streaming ")
                                    && attachments.is_empty()
                                {
                                    let terminal = terminal.as_mut().expect("terminal");
                                    match value.trim() {
                                        "paragraph" => apply_response_streaming(
                                            ResponseStreaming::Paragraph,
                                            &mut editor_preferences,
                                            &editor_preferences_tx,
                                            terminal,
                                        ),
                                        "token" => apply_response_streaming(
                                            ResponseStreaming::Token,
                                            &mut editor_preferences,
                                            &editor_preferences_tx,
                                            terminal,
                                        ),
                                        _ => terminal.set_notice(
                                            "Choose /streaming paragraph or /streaming token",
                                        ),
                                    }
                                } else if line == "/action-descriptors" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_action_descriptors_picker();
                                } else if line == "/wrap-actions" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_wrap_action_rows_picker();
                                } else if line == "/done-at" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_show_action_done_at_picker();
                                } else if line == "/cursor" && attachments.is_empty() {
                                    terminal.as_mut().expect("terminal").open_composer_cursor_style_picker();
                                } else if let Some(value) = line.strip_prefix("/cursor ")
                                    && attachments.is_empty()
                                {
                                    let style = match value.trim().to_ascii_lowercase().as_str() {
                                        "underline" => Some(ComposerCursorStyle::Underline),
                                        "bar" => Some(ComposerCursorStyle::Bar),
                                        "block" => Some(ComposerCursorStyle::Block),
                                        _ => None,
                                    };
                                    if let Some(style) = style {
                                        editor_preferences.presentation.composer_cursor_style = style;
                                        dispatch_editor_preferences_save(&editor_preferences_tx, &editor_preferences);
                                        let terminal = terminal.as_mut().expect("terminal");
                                        terminal.set_composer_cursor_style(style);
                                        terminal.set_notice(format!("Composer cursor: {}", composer_cursor_label(style)));
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Choose /cursor underline, /cursor bar, or /cursor block",
                                        );
                                    }
                                } else if line == "/animations" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_running_sweeps_picker();
                                } else if line == "/notifications" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_completion_notifications_picker();
                                } else if line == "/sound" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_completion_sound_picker();
                                } else if line == "/icons" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_icon_style_picker();
                                } else if let Some(value) = line.strip_prefix("/icons ")
                                    && attachments.is_empty()
                                {
                                    if let Some(style) = parse_icon_style(value) {
                                        editor_preferences.presentation.icons = Some(style);
                                        dispatch_editor_preferences_save(
                                            &editor_preferences_tx,
                                            &editor_preferences,
                                        );
                                        let terminal = terminal.as_mut().expect("terminal");
                                        terminal.set_icon_style(style);
                                        terminal.set_notice(format!(
                                            "Icons: {}",
                                            match style {
                                                IconStyle::NerdFont => "Nerd Font",
                                                IconStyle::Unicode => "Unicode",
                                            }
                                        ));
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Choose /icons nerd or /icons unicode",
                                        );
                                    }
                                } else if line == "/followups" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .open_active_messages_picker(steer_active_turn);
                                } else if line == "/settings" && attachments.is_empty() {
                                    terminal.as_mut().expect("terminal").open_settings();
                                } else if line == "/lsp" && attachments.is_empty() {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice(lsp_support_summary());
                                } else if line == "/extensions" && attachments.is_empty() {
                                    terminal.as_mut().expect("terminal").show_info(
                                        "Blu extensions",
                                        live_extension_summary(
                                            &extension_catalog,
                                            last_blu_discovery_error.as_deref(),
                                        ),
                                    );
                                } else if line == "/import-cancel" && attachments.is_empty() {
                                    pending_import = None;
                                    terminal.as_mut().expect("terminal").set_notice("Import cancelled. Nothing was copied.");
                                } else if line == "/import" && attachments.is_empty() {
                                    if import_task.is_some() {
                                        terminal.as_mut().expect("terminal").set_notice("An import is already in progress.");
                                    } else {
                                        pending_import = None;
                                        terminal.as_mut().expect("terminal").open_import_source_picker();
                                    }
                                } else if let Some(options) = line.strip_prefix("/import ") && attachments.is_empty() {
                                    if import_task.is_some() {
                                        terminal.as_mut().expect("terminal").set_notice("An import is already in progress.");
                                    } else {
                                        match crate::importer::parse_args(options) {
                                            Ok(options) => {
                                                pending_import = None;
                                                terminal.as_mut().expect("terminal").set_notice("Scanning import source… originals remain unchanged.");
                                                import_task = Some(tokio::spawn(async move {
                                                    let plan = crate::importer::prepare(&options).await?;
                                                    Ok(crate::importer::ImportTaskResult::Prepared(plan, !options.no_threads, !options.no_memory))
                                                }));
                                            }
                                            Err(error) => terminal.as_mut().expect("terminal").show_info("Import options", format!("{error:#}")),
                                        }
                                    }
                                } else if let Some(selection) = line.strip_prefix("/import-confirm ") && attachments.is_empty() {
                                    if let Some(plan) = pending_import.take() {
                                        let selected = match selection { "true true" => Some((true, true)), "true false" => Some((true, false)), "false true" => Some((false, true)), _ => None };
                                        if let Some((threads, memory)) = selected {
                                            terminal.as_mut().expect("terminal").set_notice("Copying selected threads and memory…");
                                            import_task = Some(tokio::spawn(async move {
                                                crate::importer::execute(plan, threads, memory).await.map(crate::importer::ImportTaskResult::Complete)
                                            }));
                                        } else { pending_import = Some(plan); }
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice("Open /import to preview a source first.");
                                    }
                                } else if line == "/customize" && attachments.is_empty() {
                                    terminal.as_mut().expect("terminal").show_info(
                                        "Effective customization",
                                        live_customization_summary(
                                            &editor_preferences,
                                            &agent_config,
                                            &extension_catalog,
                                        ),
                                    );
                                } else if line == "/colors" && attachments.is_empty() {
                                    terminal.as_mut().expect("terminal").set_notice(
                                        transcript_colors_summary(&editor_preferences),
                                    );
                                } else if line == "/color" && attachments.is_empty() {
                                    terminal.as_mut().expect("terminal").restore_composer(
                                        "/color ".to_string(),
                                        Vec::new(),
                                    );
                                    terminal.as_mut().expect("terminal").set_notice(
                                        "Use /color user-label|user-message|assistant-label|assistant-message #RRGGBB",
                                    );
                                } else if line == "/user-label" && attachments.is_empty() {
                                    terminal.as_mut().expect("terminal").restore_composer(
                                        "/user-label ".to_string(),
                                        Vec::new(),
                                    );
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice("Type the user transcript label and press Enter");
                                } else if line == "/assistant-label" && attachments.is_empty() {
                                    terminal.as_mut().expect("terminal").restore_composer(
                                        "/assistant-label ".to_string(),
                                        Vec::new(),
                                    );
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .set_notice("Type the assistant transcript label and press Enter");
                                } else if let Some(reset_cmd) = parse_usage_reset_command(line)
                                    && attachments.is_empty()
                                {
                                    match reset_cmd {
                                        UsageResetCommand::Cancel => {
                                            let notice = if pending_banked_reset.take().is_some() {
                                                "Cancelled pending banked reset."
                                            } else {
                                                "No banked reset is waiting for confirmation."
                                            };
                                            terminal.as_mut().expect("terminal").set_notice(notice);
                                        }
                                        UsageResetCommand::Confirm => {
                                            if banked_reset_task.is_some() {
                                                terminal
                                                    .as_mut()
                                                    .expect("terminal")
                                                    .set_notice("A banked reset request is already running.");
                                            } else if let Some(pending) = pending_banked_reset.take() {
                                                let lane_label = pending.lane.label();
                                                banked_reset_task = Some(tokio::spawn(async move {
                                                    execute_banked_reset_redemption(
                                                        pending.lane,
                                                        pending.account,
                                                        pending.reset_id,
                                                    )
                                                    .await
                                                }));
                                                terminal
                                                    .as_mut()
                                                    .expect("terminal")
                                                    .set_notice(format!("Redeeming {lane_label} banked reset…"));
                                            } else {
                                                terminal.as_mut().expect("terminal").set_notice(
                                                    "Run /usage reset first to inspect available banked resets.",
                                                );
                                            }
                                        }
                                        UsageResetCommand::Prepare { lane, account } => {
                                            if banked_reset_task.is_some() {
                                                terminal
                                                    .as_mut()
                                                    .expect("terminal")
                                                    .set_notice("A banked reset request is already running.");
                                            } else {
                                                let active_provider = terminal
                                                    .as_ref()
                                                    .and_then(BorgTerminal::session_provider)
                                                    .unwrap_or(provider);
                                                let target_lane = lane.or_else(|| {
                                                    borg_remote::provider_usage::provider_lane(active_provider)
                                                });
                                                match target_lane {
                                                    Some(lane) => {
                                                        banked_reset_task = Some(tokio::spawn(async move {
                                                            prepare_banked_reset(lane, account).await
                                                        }));
                                                        terminal
                                                            .as_mut()
                                                            .expect("terminal")
                                                            .set_notice(format!("Checking {} banked resets…", lane.label()));
                                                    }
                                                    None => {
                                                        terminal.as_mut().expect("terminal").show_info(
                                                            "Banked resets",
                                                            format!("{} does not offer redeemable banked resets.", active_provider.label()),
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                } else if let Some(target) = parse_usage_command(line)
                                    && attachments.is_empty()
                                {
                                    if let Err(error) = target {
                                        terminal.as_mut().expect("terminal").set_notice(error);
                                    } else if usage_summary_task.is_some() {
                                        terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_notice("Usage is still loading".to_string());
                                    } else {
                                        // A focused subagent is the session in view: its
                                        // provider and its tokens, not the director's.
                                        let view = terminal.as_ref().expect("terminal");
                                        let focused = view.focused_child().and_then(|child| {
                                            view.team_roster_snapshots()
                                                .into_iter()
                                                .find(|agent| agent.session_id == child)
                                        });
                                        let usage = focused.as_ref().map_or_else(
                                            || session_usage.clone(),
                                            |agent| SessionUsage::from_subagent(&agent.usage),
                                        );
                                        let usage_provider = target
                                            .ok()
                                            .flatten()
                                            .or_else(|| view.session_provider())
                                            .unwrap_or(provider);
                                        let journaled = view.provider_usage(usage_provider);
                                        usage_summary_task = Some(tokio::spawn(async move {
                                            usage_summary(usage_provider, &usage, journaled).await
                                        }));
                                        terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_notice("Loading usage…".to_string());
                                    }
                                } else if line == "/clear" && attachments.is_empty() {
                                    dispatch_ui_command(
                                        &ui_interaction_tx,
                                        HostCommand::ClearContext { session_id },
                                    );
                                } else if line == "/compact" && attachments.is_empty() {
                                    dispatch_ui_command(
                                        &ui_interaction_tx,
                                        HostCommand::Compact { session_id },
                                    );
                                } else if let Some(choice) = line.strip_prefix("/model-for ")
                                    && attachments.is_empty()
                                {
                                    if let Some((target, model)) = provider_model_choice(choice) {
                                        let active = terminal
                                            .as_ref()
                                            .and_then(BorgTerminal::session_provider)
                                            .unwrap_or(provider);
                                        dispatch_ui_command(
                                            &ui_interaction_tx,
                                            model_selection_command(session_id, terminal.as_ref().and_then(BorgTerminal::focused_child), active, target, model),
                                        );
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Use /model-for PROVIDER MODEL_ID.".to_string(),
                                        );
                                    }
                                } else if let Some(model) = line.strip_prefix("/model ")
                                    && attachments.is_empty()
                                {
                                    let model = model.trim().to_string();
                                    let active_provider = terminal
                                        .as_ref()
                                        .and_then(BorgTerminal::session_provider)
                                        .unwrap_or(provider);
                                    let target =
                                        CodingProvider::for_model(&model).unwrap_or(active_provider);
                                    dispatch_ui_command(
                                        &ui_interaction_tx,
                                        model_selection_command(
                                            session_id, terminal.as_ref().and_then(BorgTerminal::focused_child),
                                            active_provider,
                                            target,
                                            model.clone(),
                                        ),
                                    );
                                    terminal.as_mut().expect("terminal").open_effort_picker_for(Some(target), Some(&model));
                                } else if let Some(effort) = line.strip_prefix("/effort ")
                                    && attachments.is_empty()
                                {
                                    dispatch_ui_command(
                                        &ui_interaction_tx,
                                        configuration_selection_command(
                                            session_id,
                                            terminal.as_ref().and_then(BorgTerminal::focused_child),
                                            SessionConfigAction::SetEffort {
                                                effort: effort.trim().to_string(),
                                            },
                                        ),
                                    );
                                } else if let Some(value) = line.strip_prefix("/language ")
                                    && attachments.is_empty()
                                {
                                    if let Some(language) = ResponseLanguage::parse(value) {
                                        dispatch_ui_command(
                                            &ui_interaction_tx,
                                            HostCommand::Configure {
                                                session_id,
                                                action: SessionConfigAction::SetResponseLanguage {
                                                    language,
                                                },
                                            },
                                        );
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Unknown language. Use /language to choose one.",
                                        );
                                    }
                                } else if let Some(value) = line.strip_prefix("/ui-language ")
                                    && attachments.is_empty()
                                {
                                    if let Some(language) = UiLanguage::parse(value) {
                                        editor_preferences.presentation.ui_language = language;
                                        dispatch_editor_preferences_save(
                                            &editor_preferences_tx,
                                            &editor_preferences,
                                        );
                                        terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_ui_language(language);
                                        terminal.as_mut().expect("terminal").set_notice(format!(
                                            "{}: {}",
                                            borg_ui::localization::text(language, "Interface language"),
                                            language.name()
                                        ));
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Unknown interface language. Use /ui-language to choose one.",
                                        );
                                    }
                                } else if (line == "/ultrafast" || line.starts_with("/ultrafast ") || line.starts_with("/fast "))
                                    && attachments.is_empty()
                                {
                                    if let Some(action) = parse_speed_action(line) {
                                        dispatch_ui_command(
                                            &ui_interaction_tx,
                                            configuration_selection_command(
                                                session_id,
                                                terminal.as_ref().and_then(BorgTerminal::focused_child),
                                                action,
                                            ),
                                        );
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Choose /fast on|off|ultrafast or /ultrafast on|off (Codex/OpenAI premium, access-dependent)",
                                        );
                                    }
                                } else if let Some(value) = line.strip_prefix("/user-label ")
                                    && attachments.is_empty()
                                {
                                    match update_transcript_label(&mut editor_preferences, true, value) {
                                        Ok(()) => {
                                            dispatch_editor_preferences_save(
                                                &editor_preferences_tx,
                                                &editor_preferences,
                                            );
                                            terminal.as_mut().expect("terminal").set_transcript_labels(
                                                editor_preferences.transcript.user_label.clone(),
                                                editor_preferences.transcript.assistant_label.clone(),
                                            );
                                            terminal.as_mut().expect("terminal").set_notice(format!(
                                                "User transcript label: {}",
                                                editor_preferences.transcript.user_label
                                            ));
                                        }
                                        Err(error) => terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_notice(error.to_string()),
                                    }
                                } else if let Some(value) = line.strip_prefix("/assistant-label ")
                                    && attachments.is_empty()
                                {
                                    match update_transcript_label(&mut editor_preferences, false, value) {
                                        Ok(()) => {
                                            dispatch_editor_preferences_save(
                                                &editor_preferences_tx,
                                                &editor_preferences,
                                            );
                                            terminal.as_mut().expect("terminal").set_transcript_labels(
                                                editor_preferences.transcript.user_label.clone(),
                                                editor_preferences.transcript.assistant_label.clone(),
                                            );
                                            terminal.as_mut().expect("terminal").set_notice(format!(
                                                "Assistant transcript label: {}",
                                                editor_preferences.transcript.assistant_label
                                            ));
                                        }
                                        Err(error) => terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_notice(error.to_string()),
                                    }
                                } else if let Some(value) = line.strip_prefix("/color ")
                                    && attachments.is_empty()
                                {
                                    match update_transcript_color(&mut editor_preferences, value) {
                                        Ok(()) => {
                                            dispatch_editor_preferences_save(
                                                &editor_preferences_tx,
                                                &editor_preferences,
                                            );
                                            terminal
                                                .as_mut()
                                                .expect("terminal")
                                                .set_transcript_colors(&editor_preferences.transcript);
                                            terminal.as_mut().expect("terminal").set_notice(
                                                transcript_colors_summary(&editor_preferences),
                                            );
                                        }
                                        Err(error) => terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_notice(error.to_string()),
                                    }
                                } else if let Some(value) = line.strip_prefix("/refresh streaming ")
                                    && attachments.is_empty()
                                {
                                    match value.trim().parse::<u64>() {
                                        Ok(rate @ MIN_TUI_FPS..=MAX_TUI_FPS) => {
                                            tui_streaming_fps = rate;
                                            if let Some(terminal) = terminal.as_mut() { terminal.set_streaming_refresh_rate(rate); }
                                            editor_preferences.presentation.streaming_refresh_rate_fps =
                                                u16::try_from(rate).expect("bounded refresh rate fits u16");
                                            dispatch_editor_preferences_save(
                                                &editor_preferences_tx,
                                                &editor_preferences,
                                            );
                                            terminal.as_mut().expect("terminal").set_notice(format!(
                                                "Streaming refresh rate set to {rate} FPS"
                                            ));
                                        }
                                        _ => terminal.as_mut().expect("terminal").set_notice(format!(
                                            "Streaming refresh rate must be between {MIN_TUI_FPS} and {MAX_TUI_FPS} FPS"
                                        )),
                                    }
                                } else if let Some(value) = line.strip_prefix("/refresh ")
                                    && attachments.is_empty()
                                {
                                    match value.parse::<u64>() {
                                        Ok(fps @ MIN_TUI_FPS..=MAX_TUI_FPS) => {
                                            tui_fps = fps;
                                            render_frame_interval = tui_frame_interval(tui_fps);
                                            render_tick = tui_render_interval(render_frame_interval);
                                            interaction_tick =
                                                tui_render_interval(tui_frame_interval(tui_fps));
                                            editor_preferences.presentation.refresh_rate_fps =
                                                u16::try_from(fps)
                                                    .expect("bounded refresh rate fits u16");
                                            dispatch_editor_preferences_save(
                                                &editor_preferences_tx,
                                                &editor_preferences,
                                            );
                                            terminal.as_mut().expect("terminal").set_notice(format!(
                                                "Refresh rate set to {tui_fps} FPS"
                                            ));
                                        }
                                        _ => terminal.as_mut().expect("terminal").set_notice(format!(
                                            "Refresh rate must be between {MIN_TUI_FPS} and {MAX_TUI_FPS} FPS"
                                        )),
                                    }
                                } else if let Some(value) = line.strip_prefix("/sleep ")
                                    && attachments.is_empty()
                                {
                                    if let Some((enabled, lid)) =
                                        parse_sleep_setting(value, prevent_lid_sleep)
                                    {
                                        prevent_sleep = enabled;
                                        prevent_lid_sleep = lid;
                                        sleep_inhibitor.set_enabled(enabled);
                                        sleep_inhibitor.set_lid_enabled(lid);
                                        editor_preferences.interaction.prevent_sleep = enabled;
                                        editor_preferences.interaction.prevent_lid_sleep = lid;
                                        dispatch_editor_preferences_save(
                                            &editor_preferences_tx,
                                            &editor_preferences,
                                        );
                                        let terminal = terminal.as_mut().expect("terminal");
                                        if enabled
                                            && lid
                                            && sleep_inhibitor.lid_status()
                                                == LidSleepStatus::NeedsAuthorization
                                        {
                                            terminal.open_lid_sleep_authorization_picker();
                                        } else {
                                            terminal.set_notice(sleep_setting_notice(
                                                enabled,
                                                lid,
                                                sleep_inhibitor.lid_status(),
                                            ));
                                        }
                                    } else {
                                        terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_notice("Choose /sleep lid, /sleep idle, or /sleep off");
                                    }
                                } else if let Some(value) = line.strip_prefix("/expand-edits ")
                                    && attachments.is_empty()
                                {
                                    if let Some(policy) = parse_diff_expansion(value) {
                                        editor_preferences.presentation.diff_expansion = Some(policy);
                                        dispatch_editor_preferences_save(
                                            &editor_preferences_tx,
                                            &editor_preferences,
                                        );
                                        let terminal = terminal.as_mut().expect("terminal");
                                        terminal.set_diff_expansion(policy);
                                        terminal.set_notice(format!(
                                            "Edit diff display: {}",
                                            diff_expansion_label(policy)
                                        ));
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Choose /expand-edits expanded, collapsed, or until-next-action",
                                        );
                                    }
                                } else if let Some(value) = line.strip_prefix("/expand-thinking ")
                                    && attachments.is_empty()
                                {
                                    if let Some(enabled) = parse_on_off(value) {
                                        editor_preferences.presentation.auto_expand_thinking = enabled;
                                        dispatch_editor_preferences_save(
                                            &editor_preferences_tx,
                                            &editor_preferences,
                                        );
                                        let terminal = terminal.as_mut().expect("terminal");
                                        terminal.set_auto_expand_thinking(enabled);
                                        terminal.set_notice(format!(
                                            "Auto-expand thinking while it streams: {}",
                                            if enabled { "on" } else { "off" }
                                        ));
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Choose /expand-thinking on or /expand-thinking off",
                                        );
                                    }
                                } else if let Some(value) = line.strip_prefix("/expand-tools ")
                                    && attachments.is_empty()
                                {
                                    if let Some(enabled) = parse_on_off(value) {
                                        editor_preferences.presentation.auto_expand_tools = enabled;
                                        dispatch_editor_preferences_save(
                                            &editor_preferences_tx,
                                            &editor_preferences,
                                        );
                                        let terminal = terminal.as_mut().expect("terminal");
                                        terminal.set_auto_expand_tools(enabled);
                                        terminal.set_notice(format!(
                                            "Auto-expand other tool details: {}",
                                            if enabled { "on" } else { "off" }
                                        ));
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Choose /expand-tools on or /expand-tools off",
                                        );
                                    }
                                } else if let Some(value) = line.strip_prefix("/tool-click ")
                                    && attachments.is_empty()
                                {
                                    if let Some(behavior) = parse_tool_click_behavior(value) {
                                        editor_preferences.presentation.tool_click_behavior = behavior;
                                        dispatch_editor_preferences_save(
                                            &editor_preferences_tx,
                                            &editor_preferences,
                                        );
                                        let terminal = terminal.as_mut().expect("terminal");
                                        terminal.set_tool_click_behavior(behavior);
                                        terminal.set_notice(format!(
                                            "Tool clicks open {}",
                                            tool_click_behavior_label(behavior)
                                        ));
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Choose /tool-click fullscreen or /tool-click inline",
                                        );
                                    }
                                } else if let Some(value) = line.strip_prefix("/action-descriptors ")
                                    && attachments.is_empty()
                                {
                                    if let Some(enabled) = parse_on_off(value) {
                                        editor_preferences.presentation.action_descriptors = enabled;
                                        dispatch_editor_preferences_save(
                                            &editor_preferences_tx,
                                            &editor_preferences,
                                        );
                                        let terminal = terminal.as_mut().expect("terminal");
                                        terminal.set_action_descriptors(enabled);
                                        terminal.set_notice(format!(
                                            "Action descriptors: {}",
                                            if enabled { "on" } else { "off" }
                                        ));
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Choose /action-descriptors on or /action-descriptors off",
                                        );
                                    }
                                } else if let Some(value) = line.strip_prefix("/wrap-actions ")
                                    && attachments.is_empty()
                                {
                                    if let Some(enabled) = parse_on_off(value) {
                                        editor_preferences.presentation.wrap_action_rows = enabled;
                                        dispatch_editor_preferences_save(
                                            &editor_preferences_tx,
                                            &editor_preferences,
                                        );
                                        let terminal = terminal.as_mut().expect("terminal");
                                        terminal.set_wrap_action_rows(enabled);
                                        terminal.set_notice(format!(
                                            "Wrap action rows: {}",
                                            if enabled { "on" } else { "off" }
                                        ));
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Choose /wrap-actions on or /wrap-actions off",
                                        );
                                    }
                                } else if let Some(value) = line.strip_prefix("/done-at ")
                                    && attachments.is_empty()
                                {
                                    if let Some(enabled) = parse_on_off(value) {
                                        editor_preferences.presentation.show_action_done_at = enabled;
                                        dispatch_editor_preferences_save(
                                            &editor_preferences_tx,
                                            &editor_preferences,
                                        );
                                        let terminal = terminal.as_mut().expect("terminal");
                                        terminal.set_show_action_done_at(enabled);
                                        terminal.set_notice(format!(
                                            "Action group completion times: {}",
                                            if enabled { "on" } else { "off" }
                                        ));
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Choose /done-at on or /done-at off",
                                        );
                                    }
                                } else if let Some(value) = line.strip_prefix("/animations ")
                                    && attachments.is_empty()
                                {
                                    if let Some(enabled) = parse_on_off(value) {
                                        editor_preferences.presentation.running_sweeps = enabled;
                                        dispatch_editor_preferences_save(
                                            &editor_preferences_tx,
                                            &editor_preferences,
                                        );
                                        let terminal = terminal.as_mut().expect("terminal");
                                        terminal.set_running_sweeps(enabled);
                                        terminal.set_notice(format!(
                                            "Running sweep animations: {}",
                                            if enabled { "on" } else { "off" }
                                        ));
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Choose /animations on or /animations off",
                                        );
                                    }
                                } else if let Some(value) = line.strip_prefix("/notifications ")
                                    && attachments.is_empty()
                                {
                                    if let Some(policy) = parse_completion_alert_policy(value) {
                                        editor_preferences.interaction.completion_notifications = policy;
                                        dispatch_editor_preferences_save(
                                            &editor_preferences_tx,
                                            &editor_preferences,
                                        );
                                        let terminal = terminal.as_mut().expect("terminal");
                                        terminal.set_completion_alerts(
                                            policy,
                                            editor_preferences.interaction.completion_sound,
                                        );
                                        terminal.set_notice(format!(
                                            "Completion notifications: {}",
                                            completion_alert_policy_name(policy)
                                        ));
                                    } else {
                                        terminal.as_mut().expect("terminal").set_notice(
                                            "Choose /notifications off, unfocused, or always",
                                        );
                                    }
                                } else if let Some(value) = line.strip_prefix("/sound ")
                                    && attachments.is_empty()
                                {
                                    if let Some(policy) = parse_completion_alert_policy(value) {
                                        editor_preferences.interaction.completion_sound = policy;
                                        dispatch_editor_preferences_save(
                                            &editor_preferences_tx,
                                            &editor_preferences,
                                        );
                                        let terminal = terminal.as_mut().expect("terminal");
                                        terminal.set_completion_alerts(
                                            editor_preferences.interaction.completion_notifications,
                                            policy,
                                        );
                                        terminal.set_notice(format!(
                                            "Completion sound: {}",
                                            completion_alert_policy_name(policy)
                                        ));
                                    } else {
                                        terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_notice("Choose /sound off, unfocused, or always");
                                    }
                                } else if let Some(value) = line.strip_prefix("/followups ")
                                    && attachments.is_empty()
                                {
                                    match value.trim() {
                                        "steer" => {
                                            steer_active_turn = true;
                                            editor_preferences.interaction.active_messages =
                                                ActiveMessageBehavior::Steer;
                                            dispatch_editor_preferences_save(
                                                &editor_preferences_tx,
                                                &editor_preferences,
                                            );
                                            terminal.as_mut().expect("terminal").set_notice(
                                                "Messages sent while Borg works: send now and redirect the current turn",
                                            );
                                        }
                                        "queue" => {
                                            steer_active_turn = false;
                                            editor_preferences.interaction.active_messages =
                                                ActiveMessageBehavior::Queue;
                                            dispatch_editor_preferences_save(
                                                &editor_preferences_tx,
                                                &editor_preferences,
                                            );
                                            terminal.as_mut().expect("terminal").set_notice(
                                                "Messages sent while Borg works: send after the current turn finishes",
                                            );
                                        }
                                        _ => terminal.as_mut().expect("terminal").set_notice(
                                            "Choose /followups steer or /followups queue",
                                        ),
                                    }
                                } else if line == "/goal" || line == "/goal view" {
                                    terminal
                                        .as_mut()
                                        .expect("terminal")
                                        .show_goal(current_goal.as_ref());
                                } else if line.starts_with("/goal ") && attachments.is_empty() {
                                    match parse_goal_action(line) {
                                        Ok(action) => {
                                            let optimistic = matches!(
                                                &action,
                                                GoalAction::Pause | GoalAction::Resume | GoalAction::Clear
                                            );
                                            let terminal = terminal.as_mut().expect("terminal");
                                            if optimistic {
                                                let changed =
                                                    terminal.optimistically_apply_goal_action(&action);
                                                if changed
                                                    && matches!(&action, GoalAction::Resume)
                                                    && !matches!(
                                                        status,
                                                        SessionStatus::Starting
                                                            | SessionStatus::Running
                                                            | SessionStatus::WaitingForApproval
                                                    )
                                                {
                                                    status = SessionStatus::Starting;
                                                    sleep_inhibitor.set_turn_active(true);
                                                }
                                                interaction_dirty = true;
                                                terminal_dirty = true;
                                            }
                                            if !dispatch_host_command_without_blocking(
                                                &session_command_tx,
                                                HostCommand::Goal {
                                                    session_id,
                                                    action,
                                                },
                                            ) {
                                                terminal.set_notice("Could not reach the session actor");
                                            }
                                        }
                                        Err(error) => terminal.as_mut().expect("terminal").set_notice(error.to_string()),
                                    }
                                } else if matches!(line, "/todo" | "/todos" | "/todo view" | "/todos view")
                                    && attachments.is_empty()
                                {
                                    let terminal = terminal.as_mut().expect("terminal");
                                    let items = terminal.selected_plan().to_vec();
                                    terminal.show_plan(&items);
                                } else if (line.starts_with("/todo ") || line.starts_with("/todos "))
                                    && attachments.is_empty()
                                {
                                    let selected = terminal.as_ref().expect("terminal");
                                    let target_session_id = selected.focused_child().unwrap_or(session_id);
                                    match parse_todo_action(line, selected.selected_plan()) {
                                        Ok(action) => {
                                            dispatch_ui_command(
                                                &ui_interaction_tx,
                                                borg_ui::todo_host_command(session_id, target_session_id, action),
                                            );
                                        }
                                        Err(error) => terminal.as_mut().expect("terminal").set_notice(error.to_string()),
                                    }
                                } else if line == "/cd" && attachments.is_empty() {
                                    if resume_lookup_task.is_some() {
                                        terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_notice("Session lookup is still running".to_string());
                                    } else {
                                        let lookup_store = Arc::clone(&durable_store);
                                        let lookup_cwd = cwd.clone();
                                        let recent_directory_limit = editor_preferences.layout.recent_directory_limit as usize;
                                        resume_lookup_task = Some(tokio::spawn(async move {
                                            ResumeLookupResult::Directories(
                                                directory_options(lookup_store.as_ref(), &lookup_cwd, recent_directory_limit)
                                                    .await
                                                    .map_err(|error| format!("{error:#}")),
                                            )
                                        }));
                                terminal
                                    .as_mut()
                                    .expect("terminal")
                                    .set_notice("Loading directories…".to_string());
                                    }
                                } else if let Some(target) = line.strip_prefix("/cd ")
                                    && attachments.is_empty()
                                {
                                    if resume_lookup_task.is_some() {
                                        terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_notice("Session lookup is still running".to_string());
                                    } else if let Err(error) = session_access.switch(
                                        status,
                                        root_background_work_is_active(delivered_projection.state())
                                            || !working_subagents.is_empty(),
                                    ) {
                                        terminal.as_mut().expect("terminal").set_notice(error.to_string());
                                    } else {
                                        let lookup_store = Arc::clone(&durable_store);
                                        let directory = resolve_directory_argument(target.trim(), &cwd);
                                        let workspace = args.workspace;
                                        resume_lookup_task = Some(tokio::spawn(async move {
                                            ResumeLookupResult::SwitchDirectory(
                                                async {
                                                    let directory = directory.canonicalize().with_context(|| {
                                                        format!("no such directory: {}", directory.display())
                                                    })?;
                                                    anyhow::ensure!(directory.is_dir(), "not a directory: {}", directory.display());
                                                    let session = Uuid::new_v4();
                                                    match workspace {
                                                        Some(workspace) => {
            lookup_store.create_session_in_workspace(session, workspace).await?;
        }
                                                        None => lookup_store.create_session(session).await?,
                                                    }
                                                    Ok((session, directory))
                                                }
                                                .await
                                                .map_err(|error: anyhow::Error| format!("{error:#}")),
                                            )
                                        }));
                                    }
                                } else if line == "/resume" && attachments.is_empty() {
                                    if resume_lookup_task.is_some() {
                                        terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_notice("Session lookup is still running".to_string());
                                    } else {
                                        let lookup_sessions_dir = sessions_dir.clone();
                                        let lookup_store = Arc::clone(&durable_store);
                                        let lookup_cwd = cwd.clone();
                                        resume_lookup_task = Some(tokio::spawn(async move {
                                            ResumeLookupResult::Options(
                                                recent_session_options(
                                                    &lookup_sessions_dir,
                                                    lookup_store.as_ref(),
                                                    session_id,
                                                    &lookup_cwd,
                                                    RESUME_PICKER_SESSION_LIMIT,
                                                )
                                                .await
                                                .map_err(|error| format!("{error:#}")),
                                            )
                                        }));
                                        terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_notice("Loading saved sessions…".to_string());
                                    }
                                } else if let Some(target) = line.strip_prefix("/resume ")
                                    && attachments.is_empty()
                                {
                                    if resume_lookup_task.is_some() {
                                        terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_notice("Session lookup is still running".to_string());
                                    } else {
                                        let lookup_sessions_dir = sessions_dir.clone();
                                        let lookup_store = Arc::clone(&durable_store);
                                        let target = target.to_string();
                                        resume_lookup_task = Some(tokio::spawn(async move {
                                            ResumeLookupResult::Switch(
                                                async {
                                                    let target = resolve_resume_target(
                                                        &lookup_sessions_dir,
                                                        lookup_store.as_ref(),
                                                        session_id,
                                                        &target,
                                                    )
                                                    .await?;
                                                    if owned_by_remote_host(lookup_store.as_ref(), target).await? {
                                                        anyhow::bail!(
                                                            "this session is still owned by the background Borg remote host; reopen it from the connected remote chat instead of starting a second local writer"
                                                        );
                                                    }
                                                    Ok(target)
                                                }
                                                .await
                                                .map_err(|error: anyhow::Error| format!("{error:#}")),
                                            )
                                        }));
                                        terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .set_notice("Resolving session…".to_string());
                                    }
                                } else {
                                    match line {
                                        "/help" if attachments.is_empty() => terminal
                                            .as_mut()
                                            .expect("terminal")
                                            .open_command_palette(),
                                        "/collab" | "/collab view" if attachments.is_empty() => {
                                            if collaboration_task.is_some() {
                                                terminal.as_mut().expect("terminal").set_notice(
                                                    "Collaboration link change is still in progress."
                                                        .to_string(),
                                                );
                                            } else if collab_child.is_some() {
                                                terminal.as_mut().expect("terminal").set_notice(
                                                    "This session already has an active collaboration link. Use /collab stop first."
                                                );
                                            } else {
                                                let read_only = line == "/collab view";
                                                collaboration_task = Some(tokio::spawn(async move {
                                                    CollaborationTaskResult::Started {
                                                        read_only,
                                                        result: Box::new(
                                                            start_collaboration_host(session_id)
                                                                .await
                                                                .map_err(|error| format!("{error:#}")),
                                                        ),
                                                    }
                                                }));
                                                terminal
                                                    .as_mut()
                                                    .expect("terminal")
                                                    .set_notice("Starting collaboration link…".to_string());
                                            }
                                        }
                                        "/collab stop" if attachments.is_empty() => {
                                            if collaboration_task.is_some() {
                                                terminal.as_mut().expect("terminal").set_notice(
                                                    "Collaboration link change is still in progress."
                                                        .to_string(),
                                                );
                                            } else if let Some(mut child) = collab_child.take() {
                                                collaboration_task = Some(tokio::spawn(async move {
                                                    child.kill().await.ok();
                                                    CollaborationTaskResult::Stopped
                                                }));
                                                terminal
                                                    .as_mut()
                                                    .expect("terminal")
                                                    .set_notice("Stopping collaboration link…".to_string());
                                            } else {
                                                terminal.as_mut().expect("terminal").set_notice(
                                                    "No collaboration link is active."
                                                );
                                            }
                                        }
                                        "/remote" if attachments.is_empty() => {
                                            if matches!(
                                                status,
                                                SessionStatus::Starting
                                                    | SessionStatus::Running
                                                    | SessionStatus::WaitingForApproval
                                            ) {
                                                terminal.as_mut().expect("terminal").set_notice(
                                                    "Interrupt the current turn before connecting Borg Remote."
                                                );
                                            } else if remote_open {
                                                terminal.as_mut().expect("terminal").set_notice(
                                                    "This chat is already available in Borg Remote."
                                                );
                                            } else {
                                                // An enrolled host shares only this chat; mirroring
                                                // every local session stays a separate opt-in.
                                                let enrolled = host_config_path.is_file();
                                                if !enrolled {
                                                    shutdown_terminal(&mut terminal, &crash_context.tui_active).await;
                                                }
                                                let connected = if enrolled {
                                                    Ok(())
                                                } else {
                                                    match connect_remote_account(
                                                        "https://borg.ml",
                                                        None,
                                                        vec![cwd.clone()],
                                                        &host_config_path,
                                                    )
                                                    .await
                                                    {
                                                        Ok(()) => install_host_service(&host_config_path).await,
                                                        Err(error) => Err(error),
                                                    }
                                                };
                                                if connected.is_ok() {
                                                    let mut registration = registration_template.clone();
                                                    registration.request_id = session_id;
                                                    registration.initial_prompt = None;
                                                    let config_path = host_config_path.clone();
                                                    let mirror_store = Arc::clone(&store);
                                                    let command_tx = remote_command_tx.clone();
                                                    let (shutdown_tx, shutdown_rx) = watch::channel(false);
                                                    mirror_shutdown = Some(shutdown_tx);
                                                    mirror_task = Some(tokio::spawn(async move {
                                                        if let Err(error) = mirror_local_session(
                                                            &config_path,
                                                            mirror_store,
                                                            session_id,
                                                            registration,
                                                            command_tx,
                                                            shutdown_rx,
                                                        )
                                                        .await
                                                        {
                                                            tracing::warn!(%error, "remote mirror stopped");
                                                        }
                                                    }));
                                                    remote_open = true;
                                                }
                                                if enrolled {
                                                    terminal.as_mut().expect("terminal").set_notice(match connected {
                                                        Ok(()) => "This chat is now available at borg.ml/remote.".to_string(),
                                                        Err(error) => format!("Remote connection failed: {error:#}"),
                                                    });
                                                } else {
                                                let latest_state = store.state(session_id).await?;
                                                let latest = recent_tui_history(
                                                    store.as_ref(),
                                                    session_id,
                                                    latest_state.latest_sequence,
                                                )
                                                .await?;
                                                let mut restored = BorgTerminal::enter(
                                                    &sessions_dir,
                                                    session_id,
                                                    cwd.clone(),
                                                    &agent_config.keybindings,
                                                )?;
                                                restored.set_icon_style(icon_style_for_preference(
                                                    editor_preferences.presentation.icons,
                                                ));
                                                restored.set_local_file_links(true);
                                                restored.set_configured_model_entries(agent_config.configured_model_entries());
                                                restored.set_commit_model_gateways(agent_config.configured_model_gateways());
                                                restored.set_custom_providers(agent_config.providers.clone());
                                                restored.set_helper_preferences(&editor_preferences.interaction);
                                                restored.set_streaming_refresh_rate(u64::from(editor_preferences.presentation.streaming_refresh_rate_fps));
                                                restored.set_extension_commands(extension_catalog.api_snapshot().commands);
                                                let composer_history = store
                                                    .recent_user_messages(
                                                        session_id,
                                                        RICH_TUI_PROMPT_HISTORY_LIMIT,
                                                    )
                                                    .await?;
                                                restored.seed_composer_history(&composer_history);
                                                let (_, agents, histories) =
                                                    load_subagent_thread_state(
                                                        store.as_ref(),
                                                        &sessions_dir,
                                                        session_id,
                                                    )
                                                        .await?;
                                                restored.seed_team_roster(&agents);
                                                restored.seed_history(&latest.events);
                                                live_transcript_events = latest
                                                    .events
                                                    .iter()
                                                    .filter(|event| event.sequence == 0)
                                                    .cloned()
                                                    .collect();
                                                seed_terminal_subagent_threads(
                                                    &mut restored,
                                                    &agents,
                                                    &histories,
                                                );
                                                restored.seed_session_state(&latest_state);
                                                restored.restore_composer_draft();
                                                restored.set_notice(match connected {
                                                    Ok(()) => "Remote connected. This chat is now available at borg.ml/remote.".to_string(),
                                                    Err(error) => format!("Remote connection failed: {error:#}"),
                                                });
                                                terminal = Some(restored);
                                                crash_context.tui_active.store(true, Ordering::Release);
                                                }
                                            }
                                        }
                                        "/login" | "/connect" if attachments.is_empty() => {
                                            let active = terminal.as_ref().and_then(BorgTerminal::session_provider).unwrap_or(provider);
                                            terminal.as_mut().expect("terminal").connect_provider(active, None);
                                        }
                                        "/quit" | "/exit" if attachments.is_empty() => {
                                            user_requested_exit = true;
                                            if owner_shutdown_should_handoff_to_viewer(
                                                session_access,
                                                status,
                                                local_prompt_submission_pending(
                                                    &pending_prompt_ids,
                                                    &local_prompt_admissions,
                                                ),
                                                !working_subagents.is_empty(),
                                                control_server.as_ref(),
                                            ) {
                                                handoff_on_safe_boundary = true;
                                                detached_from_terminal = true;
                                                shutdown_terminal(&mut terminal, &crash_context.tui_active)
                                                    .await;
                                            } else {
                                                stop_sent = true;
                                                shutdown_terminal(&mut terminal, &crash_context.tui_active)
                                                    .await;
                                                dispatch_host_command_without_blocking(
                                                    &session_command_tx,
                                                    HostCommand::Stop { session_id },
                                                );
                                            }
                                        }
                                        "/interrupt" | "/stop" if attachments.is_empty() => {
                                            dispatch_host_command_without_blocking(
                                                &session_command_tx,
                                                HostCommand::Interrupt { session_id },
                                            );
                                        }
                                        _ => {
                                            if let Some(target) = target {
                                                let message_id = Uuid::new_v4();
                                                let active_provider = terminal
                                                    .as_ref()
                                                    .and_then(BorgTerminal::session_provider)
                                                    .unwrap_or(provider);
                                                let delivery = default_active_delivery(
                                                    active_provider,
                                                    steer_active_turn,
                                                    current_model.as_deref(),
                                                );
                                                terminal
                                                    .as_mut()
                                                    .expect("terminal")
                                                    .project_pending_prompt(
                                                        Some(target),
                                                        message_id,
                                                        text.clone(),
                                                        delivery,
                                                    );
                                                let command = HostCommand::Subagent {
                                                    session_id,
                                                    action: SubagentAction::Prompt {
                                                        request_id: Uuid::new_v4(),
                                                        target: target.to_string(),
                                                        message_id,
                                                        text: text.clone(),
                                                        attachments: attachments.clone(),
                                                        delivery,
                                                    },
                                                };
                                                let submission = UiPromptSubmission {
                                                    journal_session_id: target,
                                                    target: Some(target),
                                                    message_id,
                                                    rejected_text: text.clone(),
                                                    text,
                                                    attachments,
                                                    delivery,
                                                    command: Some(command),
                                                    kind: PromptSubmissionKind::Send,
                                                    started_idle_turn: false,
                                                };
                                                if let Err(submission) = dispatch_ui_prompt(
                                                    &ui_interaction_tx,
                                                    &mut pending_prompt_ids,
                                                    submission,
                                                ) {
                                                    let terminal = terminal.as_mut().expect("terminal");
                                                    terminal.reject_optimistic_prompt(
                                                        Some(target),
                                                        submission.message_id,
                                                        submission.rejected_text,
                                                        submission.attachments,
                                                    );
                                                    terminal.set_notice(
                                                        "Could not queue the prompt for durable storage".to_string(),
                                                    );
                                                    interaction_dirty = true;
                                                    terminal_dirty = true;
                                                    continue;
                                                }
                                                continue;
                                            }
                                            let active = matches!(
                                                status,
                                                SessionStatus::Starting
                                                    | SessionStatus::Running
                                                    | SessionStatus::WaitingForApproval
                                            );
                                            let active_provider = terminal
                                                .as_ref()
                                                .and_then(BorgTerminal::session_provider)
                                                .unwrap_or(provider);
                                            let (delivery, text) = if active {
                                                running_input(
                                                    &text,
                                                    active_provider,
                                                    steer_active_turn,
                                                    current_model.as_deref(),
                                                )
                                            } else {
                                                idle_input(&text)
                                            };
                                            if !text.is_empty() || !attachments.is_empty() {
                                                let message_id = Uuid::new_v4();
                                                if active {
                                                    terminal
                                                        .as_mut()
                                                        .expect("terminal")
                                                        .project_pending_prompt(
                                                            None,
                                                            message_id,
                                                            text.clone(),
                                                            delivery,
                                                        );
                                                } else {
                                                    terminal
                                                        .as_mut()
                                                        .expect("terminal")
                                                        .project_submitted_prompt(
                                                            message_id,
                                                            text.clone(),
                                                            attachments.clone(),
                                                            delivery,
                                                        );
                                                    // The local projection is the
                                                    // authoritative interaction state
                                                    // until the durable TurnStarted
                                                    // arrives. This also makes a
                                                    // second immediate input queue or
                                                    // steer instead of starting a
                                                    // competing idle turn.
                                                    status = SessionStatus::Starting;
                                                    sleep_inhibitor.set_turn_active(true);
                                                }
                                                let command = HostCommand::Prompt {
                                                    session_id,
                                                    message_id,
                                                    text: text.clone(),
                                                    attachments: attachments.clone(),
                                                    output_schema: None,
                                                    delivery,
                                                };
                                                prompt_timing = Some(PromptTiming {
                                                    message_id,
                                                    enter: borg_tui::take_last_enter_read(),
                                                    submitted: std::time::Instant::now(),
                                                    routed: None,
                                                    host: None,
                                                    idle: !active,
                                                    delivery,
                                                });
                                                let submission = UiPromptSubmission {
                                                    journal_session_id: session_id,
                                                    target: None,
                                                    message_id,
                                                    rejected_text: text.clone(),
                                                    text,
                                                    attachments,
                                                    delivery,
                                                    command: Some(command),
                                                    kind: PromptSubmissionKind::Send,
                                                    started_idle_turn: !active,
                                                };
                                                if let Err(submission) = dispatch_ui_prompt(
                                                    &ui_interaction_tx,
                                                    &mut pending_prompt_ids,
                                                    submission,
                                                ) {
                                                    let terminal = terminal.as_mut().expect("terminal");
                                                    terminal.reject_optimistic_prompt(
                                                        None,
                                                        submission.message_id,
                                                        submission.rejected_text,
                                                        submission.attachments,
                                                    );
                                                    terminal.set_notice(
                                                        "Could not queue the prompt for durable storage"
                                                            .to_string(),
                                                    );
                                                    if !active {
                                                        status = SessionStatus::Ready;
                                                        sleep_inhibitor.set_turn_active(false);
                                                    }
                                                    interaction_dirty = true;
                                                    terminal_dirty = true;
                                                    continue;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if !action_is_none
                            && terminal.is_some()
                        {
                            interaction_dirty = true;
                            terminal_dirty = true;
                        }
                    }
                    command = remote_commands.recv(), if remote_open => {
                        match command {
                            Some(command) => {
                                if !args.json && terminal.is_none() {
                                    println!("\n  ↳ remote {}", remote_command_name(&command));
                                }
                                dispatch_ui_command(&ui_interaction_tx, command);
                            }
                            None => remote_open = false,
                        }
                    }
                    _ = tokio::signal::ctrl_c() => {
                        // Without a handler the default action killed Borg outright,
                        // and the provider runtime in its own process group kept
                        // working unattended. Stop the session; a second Ctrl-C still
                        // forces the exit.
                        if !interactive {
                            if stop_sent {
                                force_quit(
                                    &mut terminal,
                                    &crash_context.tui_active,
                                    (!args.ephemeral).then_some(session_id),
                                );
                            }
                            stop_sent = true;
                            user_requested_exit = true;
                            exit_notice = Some(format!(
                                "Interrupted; Borg stopped the local session. Press {} again to exit at once.",
                                borg_ui::control_shortcut('c')
                            ));
                            dispatch_host_command_without_blocking(
                                &session_command_tx,
                                HostCommand::Stop { session_id },
                            );
                        } else if repeated_ctrl_c(&mut last_ctrl_c, std::time::Instant::now()) {
                            force_quit(
                                    &mut terminal,
                                    &crash_context.tui_active,
                                    (!args.ephemeral).then_some(session_id),
                                );
                        } else if let Some(terminal) = terminal.as_mut() {
                            terminal.handle_external_interrupt();
                            terminal_dirty = true;
                        } else {
                            eprintln!(
                                "\n  Prompt cleared. Press {} again to exit.",
                                borg_ui::control_shortcut('c')
                            );
                        }
                    }
                    signal = shutdown_signals.recv(), if shutdown_signal_open => {
                        shutdown_signal_open = false;
                        let signal = signal.context("failed to listen for a process shutdown signal")?;
                        tracing::warn!(%session_id, %signal, "restoring terminal before process shutdown");
                        let attached_prompt_pending = local_prompt_submission_pending(
                            &pending_prompt_ids,
                            &local_prompt_admissions,
                        );
                        let handoff_to_viewer = owner_shutdown_should_handoff_to_viewer(
                            session_access,
                            status,
                            attached_prompt_pending,
                            !working_subagents.is_empty() || root_background_work_is_active(delivered_projection.state()),
                            control_server.as_ref(),
                        );
                        let terminal_draft = terminal
                            .as_ref()
                            .and_then(BorgTerminal::composer_draft);
                        shutdown_terminal(&mut terminal, &crash_context.tui_active).await;
                        if !session_access.is_attached() && should_detach_on_terminal_hangup(
                            signal,
                            status,
                            attached_prompt_pending,
                            !working_subagents.is_empty() || root_background_work_is_active(delivered_projection.state()),
                        ) {
                            // A terminal emulator can disappear independently of Borg (for
                            // example, a GPU/renderer crash). Keep the durable actor and
                            // control socket alive so a new `borg resume` can attach to the
                            // in-flight turn instead of cancelling it.
                            if detached_prompt.is_none() {
                                detached_prompt = terminal_draft;
                            }
                            if handoff_to_viewer {
                                handoff_on_safe_boundary = true;
                            }
                            detached_from_terminal = true;
                            tracing::warn!(
                                %session_id,
                                %signal,
                                "terminal disappeared during an active turn; detached UI and preserved session"
                            );
                            continue;
                        }
                        if handoff_to_viewer {
                            handoff_on_safe_boundary = true;
                            detached_from_terminal = true;
                            tracing::warn!(
                                %session_id,
                                %signal,
                                "shutdown requested with an attached viewer; preserving the active turn until its boundary"
                            );
                            continue;
                        }
                        stop_sent = true;
                        user_requested_exit = true;
                        exit_notice = Some(format!(
                            "{signal} received; Borg restored the terminal and stopped the local session."
                        ));
                        dispatch_host_command_without_blocking(
                            &session_command_tx,
                            HostCommand::Stop { session_id },
                        );
                    }
                }
    }
    drop(dictation_recorder);
    if let Some(task) = dictation_task.take() {
        task.abort();
    }
    if let Some(task) = dictation_setup_task.take() {
        task.abort();
    }
    if let Some(task) = lid_sleep_auth_task.take() {
        task.abort();
    }
    if let Some(task) = dictation_start_task.take() {
        task.abort();
    }
    if let Some(task) = antigravity_preflight.take() {
        task.abort();
    }
    if let Some(task) = usage_summary_task.take() {
        task.abort();
    }
    if let Some(task) = banked_reset_task.take() {
        task.abort();
    }
    if let Some(task) = resume_lookup_task.take() {
        task.abort();
    }
    if let Some(task) = collaboration_task.take() {
        task.abort();
    }
    if let Some(task) = agent_config_poll_task.take() {
        task.abort();
    }
    if let Some(task) = child_status_sync_task.take() {
        task.abort();
    }
    if let Some(task) = projection_gap_repair_task.take() {
        task.abort();
    }
    if let Some(task) = projection_tail_repair_task.take() {
        task.abort();
    }
    if let Some(task) = stale_owner_handoff_task.take() {
        task.abort();
    }
    drop(dictation_backend);
    if let Some(terminal) = terminal.as_mut() {
        terminal.set_dictation_state(DictationState::Idle);
    }
    let tui_was_active = crash_context.tui_active.load(Ordering::Acquire);
    // A relaunch of this same session (owner handoff, reacquired ownership,
    // transient reconnect) reuses or recreates the terminal, and both paths
    // reset the composer. Capture the draft now so typed text survives.
    let composer_draft = terminal.as_ref().and_then(BorgTerminal::composer_draft);
    let preserve_terminal =
        relaunch_keeps_terminal(session_access, user_requested_exit, resume_session)
            && terminal.is_some();
    if !preserve_terminal {
        shutdown_terminal(&mut terminal, &crash_context.tui_active).await;
    }
    drop(payload_hydration_tx);
    payload_hydration_task.abort();
    drop(terminal_io_tx);
    drop(editor_preferences_tx);
    if let Err(error) = editor_preferences_task.await {
        tracing::warn!(%session_id, %error, "editor preferences writer stopped unexpectedly");
    }
    drop(ui_interaction_tx);
    if let Err(error) = ui_interaction_task.await {
        tracing::warn!(%session_id, %error, "UI interaction dispatcher stopped unexpectedly");
    }
    if session_access.is_attached() {
        // End only this viewer's attachment; do not forward Stop to its owner.
        drop(session_command_tx);
    }
    drop(session_events);
    let mut actor_panicked = false;
    let actor_error = match actor.await {
        Ok(result) => result.err(),
        Err(join_error) => {
            actor_panicked = join_error.is_panic();
            Some(anyhow::anyhow!("agent session task failed: {join_error}"))
        }
    };
    // Reopening this session means its row has to survive. Both relaunches
    // below hand an id back to the outer loop, which re-enters startup, and
    // startup refuses an id whose row is gone -- so reclaiming a row this
    // process is about to walk back into strands it, and the host dies with
    // `does not exist`. The error path already refuses to relaunch a session it
    // discarded; this is that same rule for the clean path.
    let reopen_after_detach =
        detached_prompt.is_some() && !user_requested_exit && resume_session.is_none();
    let relaunches_same_session = reopen_after_detach || resume_session == Some(session_id);
    let discarded_empty_session = if should_discard_empty_session(
        session_access,
        args.ephemeral,
        args.session_host.is_some(),
        actor_error.is_some(),
        user_requested_exit,
        relaunches_same_session,
    ) {
        match durable_store.discard_empty_session(session_id).await {
            Ok(discarded) => discarded,
            Err(error) => {
                tracing::warn!(%session_id, %error, "failed to discard empty local session");
                false
            }
        }
    } else {
        false
    };
    if let Some(error) = actor_error {
        if args.session_host.is_some() && user_requested_exit {
            tracing::warn!(%session_id, %error, "session stopped by user despite shutdown error");
            return Ok(None);
        }
        if discarded_empty_session {
            return Err(error);
        }
        let retry_prompt = relaunch_prompt(
            detached_prompt.clone().or_else(|| rewind_prompt.clone()),
            composer_draft.clone(),
            resume_session.unwrap_or(session_id),
            session_id,
        );
        if actor_panicked && tui_was_active {
            if let Some(next_session) = resume_session {
                return Ok(Some((next_session, retry_prompt, terminal)));
            }
            if retry_prompt.is_some() {
                return Ok(Some((session_id, retry_prompt, terminal)));
            }
            shutdown_terminal(&mut terminal, &crash_context.tui_active).await;
            println!("{}", resume_instructions(session_id, false));
            return Ok(None);
        }
        if tui_was_active {
            tracing::error!(%session_id, error = %error, "local agent session crashed");
            crash_context.set_retry_notice(format!(
                "The resumed session stopped unexpectedly and Borg is reconnecting: {error:#}"
            ));
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            let next_session = resume_session.unwrap_or(session_id);
            return Ok(Some((next_session, retry_prompt, terminal)));
        }
        let active_elsewhere = error
            .to_string()
            .contains("session is already active in another Borg process");
        return Err(anyhow::anyhow!(
            "{error:#}\n\n{}",
            resume_instructions(session_id, active_elsewhere)
        ));
    }
    drop(control_server);
    if let Some(shutdown) = mirror_shutdown {
        shutdown.send(true).ok();
    }
    if let Some(mut child) = collab_child {
        child.kill().await.ok();
    }
    if let Some(task) = mirror_task {
        task.await.context("remote mirror task failed")?;
    }
    if let Some(server) = local_server {
        server
            .shutdown()
            .await
            .context("failed to stop Borg-owned local llama-server")?;
    }
    if resume_session == Some(session_id)
        && !user_requested_exit
        && let Some(notice) = exit_notice.take()
    {
        println!("\n  {notice}");
    }
    if should_print_exit_resume(
        user_requested_exit,
        resume_session,
        args.ephemeral,
        discarded_empty_session,
    ) {
        if let Some(notice) = exit_notice {
            println!("\n  {notice}");
        }
        println!("\n{}", resume_instructions(session_id, false));
    }
    let next_prompt = relaunch_prompt(
        detached_prompt.or(rewind_prompt),
        composer_draft,
        resume_session.unwrap_or(session_id),
        session_id,
    );
    if reopen_after_detach {
        return Ok(Some((session_id, next_prompt, None)));
    }
    if session_access.is_attached() && !user_requested_exit && resume_session.is_none() {
        tracing::info!(%session_id, "active session owner exited; acquiring ownership");
        // The reused screen still shows the old owner's last status (often
        // "stopped" after an upgrade) until the takeover reaches first paint.
        if let Some(terminal) = terminal.as_mut() {
            terminal.set_notice("The session's host exited; reopening it here…");
            terminal.draw().ok();
        }
        return Ok(Some((session_id, next_prompt, terminal)));
    }
    let next_terminal = if resume_session.is_some() && !user_requested_exit {
        terminal
    } else {
        None
    };
    Ok(resume_session.map(|session| (session, next_prompt, next_terminal)))
}

async fn start_collaboration_host(session_id: Uuid) -> Result<(Child, String, String)> {
    let executable = std::env::current_exe().context("failed to locate the Borg executable")?;
    let relay =
        std::env::var("BORG_COLLAB_RELAY").unwrap_or_else(|_| "ws://127.0.0.1:8787".to_string());
    let mut child = TokioCommand::new(executable)
        .args(["collab", "host", &session_id.to_string(), "--relay", &relay])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("failed to start collaboration host")?;
    let stdout = child
        .stdout
        .take()
        .context("collaboration host has no stdout")?;
    let mut lines = BufReader::new(stdout).lines();
    let view = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
        .await
        .context("collaboration relay connection timed out")??
        .context("collaboration host exited before returning a view link")?
        .strip_prefix("View: ")
        .context("collaboration host returned an invalid view link")?
        .to_string();
    let control = lines
        .next_line()
        .await?
        .context("collaboration host exited before returning a control link")?
        .strip_prefix("Control: ")
        .context("collaboration host returned an invalid control link")?
        .to_string();
    Ok((child, view, control))
}

/// Parse an explicit provider route without guessing from the model ID.
fn provider_model_choice(input: &str) -> Option<(CodingProvider, String)> {
    let (alias, model) = input.split_once(' ')?;
    let provider = CodingProvider::ALL
        .into_iter()
        .find(|provider| provider.config_alias() == alias)?;
    let model = model.trim();
    (!model.is_empty()).then(|| (provider, model.to_string()))
}

/// Switch the live session's provider before applying its model when needed.
fn model_selection_command(
    session_id: Uuid,
    focused_child: Option<Uuid>,
    active: CodingProvider,
    target: CodingProvider,
    model: String,
) -> HostCommand {
    let action = if target == active {
        SessionConfigAction::SetModel { model }
    } else {
        SessionConfigAction::SetProvider {
            provider: target,
            model: Some(model),
        }
    };
    configuration_selection_command(session_id, focused_child, action)
}

fn configuration_selection_command(
    session_id: Uuid,
    target: Option<Uuid>,
    action: SessionConfigAction,
) -> HostCommand {
    let Some(target) = target else {
        return HostCommand::Configure { session_id, action };
    };
    let (provider, model, effort, fast, ultrafast) = match action {
        SessionConfigAction::SetProvider { provider, model } => {
            (Some(provider), model, None, None, None)
        }
        SessionConfigAction::SetModel { model } => (None, Some(model), None, None, None),
        SessionConfigAction::SetEffort { effort } => (None, None, Some(effort), None, None),
        SessionConfigAction::SetFast { enabled } => (None, None, None, Some(enabled), None),
        SessionConfigAction::SetUltrafast { enabled } => (None, None, None, None, Some(enabled)),
        _ => unreachable!("configuration selection requires a model, effort, or speed action"),
    };
    HostCommand::Subagent {
        session_id,
        action: SubagentAction::Configure {
            request_id: Uuid::new_v4(),
            target: target.to_string(),
            provider,
            model,
            effort,
            fast,
            ultrafast,
        },
    }
}

/// Reads an API key from the terminal without echoing it and stores it in the
/// borg credential store. Must run with the TUI torn down.
/// `borg login [PROVIDER] [--api-key]`: connect a provider the way it actually
/// authenticates, and never dead-end on a provider that has no sign-in flow.
pub(crate) async fn login_command(
    provider: Option<crate::cli::RemoteProviderArg>,
    api_key: bool,
    auth_file: Option<PathBuf>,
    account: Option<String>,
) -> Result<()> {
    if let Some(name) = account {
        let provider: CodingProvider = provider
            .context("--account needs a provider: borg login claude --account NAME")?
            .into();
        let lane = provider_lane(provider)
            .with_context(|| format!("{} keeps no subscription logins", provider.label()))?;
        if lane.auth_provider().is_some() && !api_key {
            terminal_subscription_login(provider, Some(&name), true).await?;
            return Ok(());
        }
        // A key-billed plan is connected by pasting its key, so naming one
        // starts an additional subscription rather than reusing the single key.
        println!(
            "Paste the {} key for the login you are naming {name} (input hidden), then press Enter:",
            lane.label()
        );
        io::stdout().flush().ok();
        let key = read_secret_line()?;
        let kind = if lane.key_lane().is_some() && !api_key {
            borg_provider::subscriptions::AccountKind::Subscription
        } else {
            borg_provider::subscriptions::AccountKind::ApiKey
        };
        borg_provider::subscriptions::add_key(lane, kind, &name, &key)?;
        println!("{} login {name} connected and selected.", lane.label());
        return Ok(());
    }
    if let Some(path) = auth_file {
        anyhow::ensure!(
            provider.map(CodingProvider::from) == Some(CodingProvider::Codex) && !api_key,
            "--auth-file selects an existing ChatGPT subscription only"
        );
        borg_provider::openai_subscription::select_auth_file(&path)?;
        borg_provider::credentials::set_openai_auth_mode(
            borg_provider::credentials::OpenAiAuthMode::Subscription,
        )?;
        println!("ChatGPT subscription authority selected in place. No tokens were copied.");
        return Ok(());
    }
    let Some(provider) = provider else {
        println!("Providers on this machine:\n");
        for provider in [
            CodingProvider::Codex,
            CodingProvider::Claude,
            CodingProvider::Gemini,
            CodingProvider::OpenCode,
            CodingProvider::Grok,
            CodingProvider::Muse,
            CodingProvider::OpenRouter,
            CodingProvider::Vercel,
            CodingProvider::Kimi,
            CodingProvider::Glm,
            CodingProvider::Qwen,
            CodingProvider::OpenAiCompatible,
        ] {
            let state = if provider_connection_ready(provider).await {
                "connected"
            } else {
                "not connected"
            };
            println!(
                "  {:<18} {state:<14} {}",
                provider_name(provider),
                credential_guidance(provider)
            );
        }
        println!("\nRun `borg login <provider>` to connect one.");
        return Ok(());
    };
    let provider: CodingProvider = provider.into();
    match provider {
        CodingProvider::Codex | CodingProvider::Claude | CodingProvider::OpenCode if api_key => {
            println!("{}", authenticate_provider(provider, true).await?);
        }
        CodingProvider::Anthropic | CodingProvider::OpenRouter | CodingProvider::Vercel => {
            let path = prompt_and_store_api_key(provider)?;
            println!("{} API key saved to {}.", provider.label(), path.display());
        }
        CodingProvider::Gemini if api_key => {
            anyhow::bail!(
                "Gemini bills only the Google account subscription; run `borg login gemini`"
            );
        }
        CodingProvider::Codex
        | CodingProvider::Claude
        | CodingProvider::Gemini
        | CodingProvider::OpenCode
        | CodingProvider::Grok
        | CodingProvider::Muse => {
            println!("{}", authenticate_provider(provider, false).await?);
        }
        CodingProvider::Kimi | CodingProvider::Glm | CodingProvider::Qwen => {
            let plan = coding_plan_for(provider).expect("matched a coding-plan provider");
            println!(
                "Paste your {} key (input hidden), then press Enter:",
                plan.label()
            );
            io::stdout().flush().ok();
            let key = read_secret_line()?;
            let path = borg_provider::credentials::store_api_key(plan.credential(), &key)?;
            borg_provider::credentials::set_active_subscription(plan.id())?;
            println!(
                "{} connected · key saved to {} · served directly by Borg, no CLI required",
                plan.label(),
                path.display()
            );
        }
        CodingProvider::OpenAiCompatible => {
            anyhow::bail!(
                "{} has no sign-in flow; {}",
                provider.label(),
                credential_guidance(provider)
            );
        }
    }
    Ok(())
}

use borg_remote::provider_usage::{lane_provider, provider_lane};

/// `borg accounts`: every connected subscription login, what it has left and
/// when each window resets, plus whether turns may switch between them. The
/// active login is the one the next turn bills.
pub(crate) async fn accounts_command(json: bool) -> Result<()> {
    use borg_provider::subscriptions::Lane;
    let mut rows = Vec::new();
    for lane in Lane::ALL
        .into_iter()
        .filter(|lane| lane.named_subscriptions())
    {
        rows.push((
            lane,
            borg_remote::provider_usage::subscription_accounts(lane_provider(lane)).await,
            borg_provider::subscriptions::strategy(lane),
        ));
    }
    if json {
        let payload = rows
            .iter()
            .map(|(lane, accounts, strategy)| {
                serde_json::json!({
                    "provider": lane_provider(*lane),
                    "lane": lane.id(),
                    "strategy": strategy.id(),
                    "accounts": accounts,
                })
            })
            .collect::<Vec<_>>();
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }
    for (index, (lane, accounts, strategy)) in rows.into_iter().enumerate() {
        if index > 0 {
            println!();
        }
        print_account_rows(lane, &accounts, strategy);
    }
    Ok(())
}

/// `borg accounts use`: make one connected login the one turns bill.
pub(crate) async fn use_account_command(
    provider: crate::cli::SubscriptionProviderArg,
    account: String,
) -> Result<()> {
    let lane: borg_provider::subscriptions::Lane = provider.into();
    borg_provider::subscriptions::activate(
        lane,
        borg_provider::subscriptions::AccountKind::Subscription,
        &account,
    )
    .await?;
    println!("{} turns now use the {account} login.", lane.label());
    let accounts = borg_remote::provider_usage::subscription_accounts(lane_provider(lane)).await;
    print_account_rows(
        lane,
        &accounts,
        borg_provider::subscriptions::strategy(lane),
    );
    Ok(())
}

/// `borg accounts remove`: forget a connected login, deleting the credentials
/// Borg stored for it.
pub(crate) async fn remove_account_command(
    provider: crate::cli::SubscriptionProviderArg,
    account: String,
) -> Result<()> {
    let lane: borg_provider::subscriptions::Lane = provider.into();
    borg_provider::subscriptions::remove(
        lane,
        borg_provider::subscriptions::AccountKind::Subscription,
        &account,
    )?;
    println!("Removed the {account} {} login.", lane.label());
    let accounts = borg_remote::provider_usage::subscription_accounts(lane_provider(lane)).await;
    print_account_rows(
        lane,
        &accounts,
        borg_provider::subscriptions::strategy(lane),
    );
    Ok(())
}

/// `borg accounts strategy`: choose whether turns may switch between the
/// several logins of one provider on their own.
pub(crate) async fn strategy_account_command(
    provider: crate::cli::SubscriptionProviderArg,
    strategy: crate::cli::AccountStrategyArg,
) -> Result<()> {
    let lane: borg_provider::subscriptions::Lane = provider.into();
    let strategy: borg_provider::subscriptions::Strategy = strategy.into();
    borg_provider::subscriptions::set_strategy(lane, strategy)?;
    println!("{} logins switch {}.", lane.label(), strategy.label());
    let accounts = borg_remote::provider_usage::subscription_accounts(lane_provider(lane)).await;
    print_account_rows(lane, &accounts, strategy);
    Ok(())
}

/// `borg accounts reset`: inspect or redeem a banked quota reset on a
/// connected subscription login. Without `--confirm`, only previews available
/// resets so a reset is never spent accidentally.
pub(crate) async fn reset_account_command(
    provider: crate::cli::SubscriptionProviderArg,
    account: Option<String>,
    id: Option<String>,
    confirm: bool,
    json: bool,
) -> Result<()> {
    let lane: borg_provider::subscriptions::Lane = provider.into();
    if !borg_provider::banked_resets::supports_banked_resets(lane) {
        let message = borg_provider::banked_resets::unsupported_banked_resets_reason(lane);
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "supported": false,
                    "lane": lane.id(),
                    "message": message,
                }))?
            );
            return Ok(());
        }
        anyhow::bail!("{message}");
    }
    let (account_name, summary) =
        borg_provider::banked_resets::inspect_lane_resets(lane, account.as_deref()).await?;
    if !confirm {
        let selected = if summary.is_empty() {
            None
        } else {
            borg_provider::banked_resets::select_reset_to_redeem(&summary, id.as_deref())
                .ok()
                .flatten()
        };
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "dry_run": true,
                    "supported": true,
                    "lane": lane.id(),
                    "account": account_name,
                    "banked_resets": summary,
                    "selected": selected,
                }))?
            );
            return Ok(());
        }
        println!("{} · {} banked resets", lane.label(), account_name);
        if summary.is_empty() {
            println!("  No banked resets available on this account.");
            return Ok(());
        }
        let mut lines = Vec::new();
        append_banked_reset_summary_lines(&mut lines, &summary, false);
        for line in lines {
            println!("{line}");
        }
        println!();
        let id_flag = id
            .as_deref()
            .or_else(|| selected.as_ref().map(|r| r.id.as_str()))
            .map(|id| format!(" --id {id}"))
            .unwrap_or_default();
        println!(
            "Dry run only — redeeming consumes one reset and cannot be undone.\nRe-run with: borg accounts reset {} {}{id_flag} --confirm",
            lane.id(),
            account_name,
        );
        return Ok(());
    }
    let (account_name, chosen, result) =
        borg_provider::banked_resets::redeem_lane_reset(lane, Some(&account_name), id.as_deref())
            .await?;
    borg_remote::provider_usage::clear_login_dependent_usage_caches().await;
    let accounts = borg_remote::provider_usage::subscription_accounts(lane_provider(lane)).await;
    if json {
        let updated = accounts
            .iter()
            .find(|candidate| candidate.name == account_name);
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "dry_run": false,
                "lane": lane.id(),
                "account": account_name,
                "reset": chosen,
                "result": result,
                "updated_account": updated,
            }))?
        );
        return Ok(());
    }
    println!("{}", result.message);
    if !accounts.is_empty() {
        println!();
        print_account_rows(
            lane,
            &accounts,
            borg_provider::subscriptions::strategy(lane),
        );
    }
    Ok(())
}

fn print_account_rows(
    lane: borg_provider::subscriptions::Lane,
    accounts: &[borg_remote::ProviderAccount],
    strategy: borg_provider::subscriptions::Strategy,
) {
    println!(
        "{} subscriptions · switching {}",
        lane.label(),
        strategy.label()
    );
    if accounts.is_empty() {
        println!("  none connected · {}", lane.connect_hint());
        return;
    }
    for account in accounts {
        let marker = if account.active { "*" } else { " " };
        let capacity = match account.usage.as_ref() {
            Some(usage) if !usage.windows.is_empty() => account_window_text(usage),
            Some(usage) => usage
                .detail
                .clone()
                .unwrap_or_else(|| "no quota reported".to_string()),
            None => account
                .detail
                .clone()
                .unwrap_or_else(|| "usage unavailable".to_string()),
        };
        println!(" {marker} {:<14} {capacity}", account.name);
    }
}

fn account_window_text(usage: &borg_remote::ProviderUsage) -> String {
    let mut parts: Vec<String> = usage
        .windows
        .iter()
        .map(|window| {
            let left = 100_u8.saturating_sub(window.used_percent.min(100));
            match window.resets_at {
                Some(reset) => format!(
                    "{} {left}% left, resets {}",
                    window.label,
                    reset_text(reset, Utc::now())
                ),
                None => format!("{} {left}% left", window.label),
            }
        })
        .collect();
    if usage.banked_reset_count > 0 {
        let noun = if usage.banked_reset_count == 1 {
            "banked reset"
        } else {
            "banked resets"
        };
        parts.push(format!("{} {noun}", usage.banked_reset_count));
    }
    parts.join(" · ")
}

/// The coding plan a provider is served by, if it is a plan provider.
fn coding_plan_for(provider: CodingProvider) -> Option<borg_provider::Plan> {
    match provider {
        CodingProvider::Kimi => Some(borg_provider::Plan::KimiCode),
        CodingProvider::Glm => Some(borg_provider::Plan::GlmCoding),
        CodingProvider::Qwen => Some(borg_provider::Plan::QwenCoding),
        _ => None,
    }
}

/// One line telling a user how a provider gets its credentials.
fn credential_guidance(provider: CodingProvider) -> &'static str {
    match provider {
        CodingProvider::Codex => {
            "`borg login codex` (ChatGPT) or `borg login codex --api-key` (API billing); /login switches saved credentials"
        }
        CodingProvider::Claude => {
            "`borg login claude` (Claude subscription) or `borg login claude --api-key` (API billing); /login switches saved credentials"
        }
        CodingProvider::Gemini => "`borg login gemini` runs the official Antigravity CLI sign-in",
        CodingProvider::OpenCode => {
            "`borg login opencode --api-key` (Go subscription key), then /model → OpenCode Go"
        }
        CodingProvider::Grok => {
            "`borg login grok` runs the Grok Build sign-in (or set XAI_API_KEY for the API)"
        }
        CodingProvider::Muse => {
            "`borg login muse` runs the Muse Code sign-in (or set META_API_KEY for CI)"
        }
        CodingProvider::Anthropic => {
            "`borg login anthropic` stores an Anthropic API key for the API lane"
        }
        CodingProvider::OpenRouter => "`borg login openrouter` stores an OpenRouter API key",
        CodingProvider::Vercel => {
            "`borg login vercel` stores a Vercel AI Gateway key (VERCEL_AI_GATEWAY_API_KEY)"
        }
        CodingProvider::Kimi => "`borg login kimi` selects the Kimi Code plan and stores its key",
        CodingProvider::Glm => "`borg login glm` selects the GLM Coding Plan and stores its key",
        CodingProvider::Qwen => {
            "`borg login qwen` selects the Alibaba Cloud Coding Plan and stores its key"
        }
        CodingProvider::OpenAiCompatible => {
            "set BORG_OPENAI_COMPATIBLE_BASE_URL (and BORG_OPENAI_COMPATIBLE_API_KEY if required)"
        }
    }
}

fn prompt_and_store_api_key(provider: CodingProvider) -> Result<PathBuf> {
    let credential = match provider {
        CodingProvider::Codex => borg_provider::credentials::ApiKeyCredential::OpenAi,
        CodingProvider::OpenCode => borg_provider::credentials::ApiKeyCredential::OpenCodeGo,
        CodingProvider::Kimi => borg_provider::credentials::ApiKeyCredential::Kimi,
        CodingProvider::Glm => borg_provider::credentials::ApiKeyCredential::Zai,
        CodingProvider::Qwen => borg_provider::credentials::ApiKeyCredential::Qwen,
        CodingProvider::Claude => borg_provider::credentials::ApiKeyCredential::Anthropic,
        CodingProvider::OpenRouter => borg_provider::credentials::ApiKeyCredential::OpenRouter,
        CodingProvider::Vercel => borg_provider::credentials::ApiKeyCredential::Vercel,
        other => anyhow::bail!("{} does not use a borg-managed API key", other.label()),
    };
    let key_label = if provider == CodingProvider::OpenCode {
        "OpenCode Go subscription"
    } else {
        provider.label()
    };
    println!("Paste your {key_label} key (input hidden), then press Enter:");
    io::stdout().flush().ok();
    let key = if io::stdin().is_terminal() {
        read_hidden_line().context("failed to read API key")?
    } else {
        use std::io::Read;
        let mut key = String::new();
        io::stdin().take(16 * 1024).read_to_string(&mut key)?;
        key
    };
    borg_provider::credentials::store_api_key(credential, &key)
}

async fn provider_connection_ready(provider: CodingProvider) -> bool {
    if provider == CodingProvider::Gemini {
        borg_provider::antigravity::quota().await.is_ok()
    } else if provider == CodingProvider::Codex
        && !borg_provider::credentials::openai_uses_api_key()
    {
        borg_provider::provider::read_codex_subscription_status()
            .await
            .unwrap_or_else(|_| provider_credentials_present(provider))
    } else {
        provider_credentials_present(provider)
    }
}

/// `borg login PROVIDER [--api-key]` in a plain terminal: paste a key and bill
/// it, or sign in and bill the subscription.
async fn authenticate_provider(provider: CodingProvider, api: bool) -> Result<String> {
    use borg_provider::credentials::{self, OpenAiAuthMode};
    if api {
        prompt_and_store_api_key(provider)?;
        if provider == CodingProvider::Codex {
            credentials::set_openai_auth_mode(OpenAiAuthMode::ApiKey)?;
            return Ok(
                "OpenAI API billing selected · pay per use. ChatGPT login kept.".to_string(),
            );
        }
        if provider == CodingProvider::Claude {
            credentials::set_claude_uses_api_key(true)?;
            return Ok(
                "Anthropic API billing selected · pay per use. Claude login kept.".to_string(),
            );
        }
        if provider == CodingProvider::OpenCode {
            return Ok(
                match borg_provider::refresh_opencode_go_model_catalog().await {
                    Ok(_) => {
                        "OpenCode Go key selected. Choose a Go subscription model with /model."
                            .to_string()
                    }
                    Err(error) => format!(
                        "OpenCode Go key saved. Model list unavailable: {error}. Run `borg login opencode --api-key` again to retry."
                    ),
                },
            );
        }
        return Ok(format!("{} API key saved.", provider.label()));
    }
    if provider == CodingProvider::Codex {
        keep_codex_api_key()?;
    }
    terminal_subscription_login(provider, None, true).await?;
    select_subscription_billing(provider)
}

/// Sign in from a plain terminal. Claude and ChatGPT print their
/// link with a QR code for a phone; with `read_codes`, a code or address
/// pasted back from a browser elsewhere is read from stdin. Other providers
/// run their own CLI's login.
async fn terminal_subscription_login(
    provider: CodingProvider,
    account: Option<&str>,
    read_codes: bool,
) -> Result<()> {
    if !matches!(provider, CodingProvider::Codex | CodingProvider::Claude) {
        return login_provider(provider).await;
    }
    let codes = read_codes.then(|| {
        let (codes, pasted) = mpsc::unbounded_channel();
        std::thread::spawn(move || {
            for line in io::stdin().lines() {
                let Ok(line) = line else { break };
                if !line.trim().is_empty() && codes.send(line).is_err() {
                    break;
                }
            }
        });
        pasted
    });
    let print = |line: &str| {
        println!("{line}");
        let qr = line
            .split_whitespace()
            .find(|word| word.starts_with("https://"))
            .and_then(|url| borg_tui::sign_in_qr(url.trim_end_matches(['.', ',', ')'])));
        for row in qr.into_iter().flatten() {
            println!("\x1b[30;47m{row}\x1b[0m");
        }
    };
    match account {
        Some(name) => {
            borg_remote::login_provider_account_with_output(provider, name, codes, print).await
        }
        None => borg_remote::login_provider_with_output(provider, codes, print).await,
    }
}

/// Keep an API key that only Codex's own login file holds before a ChatGPT
/// sign-in replaces that login.
fn keep_codex_api_key() -> Result<()> {
    use borg_provider::credentials;
    if credentials::stored_api_key(credentials::ApiKeyCredential::OpenAi).is_none()
        && let Some(key) = credentials::codex_auth_json()
            .and_then(|auth| auth["OPENAI_API_KEY"].as_str().map(str::to_string))
        && !key.trim().is_empty()
    {
        credentials::store_api_key(credentials::ApiKeyCredential::OpenAi, &key)?;
    }
    Ok(())
}

/// Bill `provider` to its subscription login rather than a saved API key.
fn select_subscription_billing(provider: CodingProvider) -> Result<String> {
    use borg_provider::credentials::{self, OpenAiAuthMode};
    if provider == CodingProvider::Codex {
        credentials::set_openai_auth_mode(OpenAiAuthMode::Subscription)?;
        return Ok("ChatGPT subscription selected. Saved OpenAI API key kept.".to_string());
    }
    if provider == CodingProvider::Claude {
        credentials::set_claude_uses_api_key(false)?;
        return Ok("Claude subscription selected. Saved Anthropic API key kept.".to_string());
    }
    Ok(format!("Connected {}.", provider.label()))
}

/// Switch to the model that was waiting for a login on `lane`, once its
/// provider can actually serve a turn.
async fn switch_to_pending_model(
    terminal: &mut BorgTerminal,
    lane: borg_provider::subscriptions::Lane,
    session_id: Uuid,
    fallback: CodingProvider,
    operations: &mpsc::UnboundedSender<UiInteractionOperation>,
) {
    let Some((target, model)) = terminal.pending_model(lane) else {
        return;
    };
    if !provider_connection_ready(target).await {
        return;
    }
    terminal.clear_pending_model();
    terminal.close_settings();
    let model = if model.is_empty() {
        default_model_for_provider(target).unwrap_or_default()
    } else {
        model
    };
    if model.is_empty()
        || (target == CodingProvider::OpenCode && !model.starts_with("opencode-go/"))
    {
        terminal.open_model_picker();
        return;
    }
    let active = terminal.session_provider().unwrap_or(fallback);
    dispatch_ui_command(
        operations,
        model_selection_command(
            session_id,
            terminal.focused_child(),
            active,
            target,
            model.clone(),
        ),
    );
    terminal.open_effort_picker_for(Some(target), Some(&model));
}

/// A subscription sign-in running beside the TUI, so the screen stays live
/// while the provider waits for the browser.
struct SubscriptionLogin {
    lane: borg_provider::subscriptions::Lane,
    /// The login being added, or `None` to sign the current one in again.
    account: Option<String>,
    /// Codes or addresses the user pastes back from a browser elsewhere.
    codes: mpsc::UnboundedSender<String>,
    task: tokio::task::JoinHandle<Result<()>>,
}

impl SubscriptionLogin {
    fn start(
        lane: borg_provider::subscriptions::Lane,
        account: Option<String>,
    ) -> (Self, mpsc::UnboundedReceiver<String>) {
        let (output_tx, output) = mpsc::unbounded_channel();
        let (codes, pasted) = mpsc::unbounded_channel();
        let provider = lane_provider(lane);
        let name = account.clone();
        let task = tokio::spawn(async move {
            let send = move |line: &str| {
                let _ = output_tx.send(line.to_string());
            };
            match name {
                Some(name) => {
                    borg_remote::login_provider_account_with_output(
                        provider,
                        &name,
                        Some(pasted),
                        send,
                    )
                    .await
                }
                None => borg_remote::login_provider_with_output(provider, Some(pasted), send).await,
            }
        });
        (
            Self {
                lane,
                account,
                codes,
                task,
            },
            output,
        )
    }
}

/// A key typed at a terminal (echo off) or piped in, trimmed. Never empty: a
/// blank entry means nothing was connected.
fn read_secret_line() -> Result<String> {
    let key = if io::stdin().is_terminal() {
        read_hidden_line().context("failed to read API key")?
    } else {
        use std::io::Read;
        let mut key = String::new();
        io::stdin().take(16 * 1024).read_to_string(&mut key)?;
        key
    };
    let key = key.trim().to_string();
    anyhow::ensure!(!key.is_empty(), "no key entered; nothing was saved");
    Ok(key)
}

/// Line editor with echo suppressed. Only printable characters, backspace and
/// Enter are honoured; Esc and Ctrl-C abort so a mistyped key is never stored.
fn read_hidden_line() -> Result<String> {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

    enable_raw_mode().context("failed to enter raw mode for hidden input")?;
    let result = (|| -> Result<String> {
        let mut key = String::new();
        loop {
            match crossterm::event::read()? {
                Event::Key(KeyEvent {
                    code, modifiers, ..
                }) => match code {
                    KeyCode::Enter => break,
                    KeyCode::Backspace => {
                        key.pop();
                    }
                    KeyCode::Esc => anyhow::bail!("cancelled"),
                    KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
                        anyhow::bail!("cancelled");
                    }
                    KeyCode::Char(character) => key.push(character),
                    _ => {}
                },
                Event::Paste(text) => key.push_str(&text),
                _ => {}
            }
        }
        Ok(key)
    })();
    disable_raw_mode().ok();
    discard_pending_terminal_input();
    println!();
    result
}

fn force_quit(
    terminal: &mut Option<BorgTerminal>,
    tui_active: &AtomicBool,
    resume: Option<Uuid>,
) -> ! {
    tui_active.store(false, Ordering::Release);
    // Restore modes without dropping the potentially large transcript or
    // waiting for task/runtime teardown on the second Ctrl-C.
    if let Some(terminal) = terminal.as_mut() {
        terminal.restore_terminal();
    }
    // The detached host keeps the session alive, so a forced exit must still
    // tell the user how to get back to it. Print after the terminal is
    // restored so the line lands on the primary screen, and flush explicitly
    // because `process::exit` skips stdout teardown.
    if let Some(session_id) = resume {
        println!("\n{}", resume_instructions(session_id, false));
        let _ = io::stdout().flush();
    }
    std::process::exit(130);
}

async fn shutdown_terminal(terminal: &mut Option<BorgTerminal>, tui_active: &AtomicBool) {
    tui_active.store(false, Ordering::Release);
    if let Some(terminal) = terminal.take() {
        terminal.shutdown().await;
    }
}

struct ShutdownSignals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    hangup: tokio::signal::unix::Signal,
}

impl ShutdownSignals {
    fn new() -> io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};

            Ok(Self {
                terminate: signal(SignalKind::terminate())?,
                hangup: signal(SignalKind::hangup())?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    async fn recv(&mut self) -> io::Result<&'static str> {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.terminate.recv() => Ok("SIGTERM"),
                _ = self.hangup.recv() => Ok("SIGHUP"),
            }
        }
        #[cfg(not(unix))]
        {
            std::future::pending().await
        }
    }
}

const DOUBLE_CTRL_C_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);

fn resume_instructions(session_id: Uuid, active_elsewhere: bool) -> String {
    let warning = if active_elsewhere {
        "Close the other Borg process before resuming.\n\n"
    } else {
        Default::default()
    };
    format!("{warning}Copy and paste the line below to resume:\nborg resume {session_id}")
}

/// A relaunch that stays in Borg keeps the alternate screen: switching
/// sessions, or a viewer taking over after its owner exited. Leaving it in
/// between flashes the underlying shell before the next session paints.
fn relaunch_keeps_terminal(
    access: LocalSessionAccess,
    user_requested_exit: bool,
    resume_session: Option<Uuid>,
) -> bool {
    !user_requested_exit && (resume_session.is_some() || access.is_attached())
}

fn should_print_exit_resume(
    user_requested_exit: bool,
    resume_session: Option<Uuid>,
    ephemeral: bool,
    discarded_empty_session: bool,
) -> bool {
    user_requested_exit && resume_session.is_none() && !ephemeral && !discarded_empty_session
}

fn should_detach_on_terminal_hangup(
    signal: &str,
    status: SessionStatus,
    prompt_submission_pending: bool,
    subagents_working: bool,
) -> bool {
    signal == "SIGHUP"
        && should_detach_on_terminal_loss(status, prompt_submission_pending, subagents_working)
}

fn should_detach_on_terminal_loss(
    status: SessionStatus,
    prompt_submission_pending: bool,
    subagents_working: bool,
) -> bool {
    prompt_submission_pending
        || subagents_working
        || matches!(
            status,
            SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingForApproval
        )
}

fn committed_prompt_id(kind: &SessionEventKind) -> Option<Uuid> {
    match kind {
        SessionEventKind::Message {
            message_id,
            actor: EventActor::User,
            status: MessageStatus::Complete | MessageStatus::Failed,
            ..
        } => Some(*message_id),
        _ => None,
    }
}

fn repeated_ctrl_c(last: &mut Option<std::time::Instant>, now: std::time::Instant) -> bool {
    let repeated = last
        .is_some_and(|previous| now.saturating_duration_since(previous) <= DOUBLE_CTRL_C_WINDOW);
    *last = (!repeated).then_some(now);
    repeated
}

/// Prompt text to seed into the relaunched session's composer. An explicit
/// detached/rewind prompt wins; otherwise the unsent composer draft carries
/// over only when the same session is being relaunched.
fn relaunch_prompt(
    explicit: Option<(String, Vec<PathBuf>)>,
    composer_draft: Option<(String, Vec<PathBuf>)>,
    next_session: Uuid,
    session_id: Uuid,
) -> Option<(String, Vec<PathBuf>)> {
    explicit.or_else(|| {
        (next_session == session_id)
            .then_some(composer_draft)
            .flatten()
    })
}

fn local_resume_error_is_retryable(error: &anyhow::Error) -> bool {
    let message = format!("{error:#}").to_ascii_lowercase();
    message.contains("pool timed out") || message.contains("no space left on device")
}

fn next_local_resume_retry_delay(delay: std::time::Duration) -> std::time::Duration {
    delay
        .checked_mul(2)
        .unwrap_or(LOCAL_RESUME_RETRY_MAX_DELAY)
        .min(LOCAL_RESUME_RETRY_MAX_DELAY)
}

async fn resolve_resume_target(
    sessions_dir: &Path,
    store: &dyn SessionStore,
    current: Uuid,
    value: &str,
) -> Result<Uuid> {
    let value = value.trim();
    let target = if matches!(value, "--last" | "last") {
        latest_session_id_excluding(sessions_dir, store, current)
            .await?
            .context("there are no other local Borg sessions to resume")?
    } else {
        let target = value
            .parse::<Uuid>()
            .with_context(|| format!("invalid Borg session id: {value}"))?;
        session_id_if_present(store, target).await?
    };
    anyhow::ensure!(target != current, "that Borg session is already active");
    Ok(target)
}

async fn resolve_resume_switch(
    sessions_dir: &Path,
    store: &dyn SessionStore,
    current: Uuid,
    value: &str,
    access: LocalSessionAccess,
    status: SessionStatus,
    subagents_working: bool,
) -> Result<(Uuid, SessionSwitch)> {
    let target = resolve_resume_target(sessions_dir, store, current, value).await?;
    if owned_by_remote_host(store, target).await? {
        anyhow::bail!(
            "this session is still owned by the background Borg remote host; reopen it from the connected remote chat instead of starting a second local writer"
        );
    }
    let switch = access.switch(
        status,
        root_background_work_is_active(&store.state(current).await?) || subagents_working,
    )?;
    Ok((target, switch))
}

async fn latest_session_id_excluding(
    sessions_dir: &Path,
    store: &dyn SessionStore,
    current: Uuid,
) -> Result<Option<Uuid>> {
    Ok(recent_session_ids(sessions_dir, store)
        .await?
        .into_iter()
        .find(|session| *session != current))
}

async fn recent_session_ids(sessions_dir: &Path, store: &dyn SessionStore) -> Result<Vec<Uuid>> {
    fs::create_dir_all(sessions_dir)?;
    let mut summaries = store.list_sessions(10_000).await?;
    sort_sessions_by_activity(&mut summaries);
    Ok(summaries
        .into_iter()
        .filter(|session| session_has_resumable_activity(&session.state))
        .map(|session| session.session_id)
        .collect())
}

fn session_has_resumable_activity(state: &borg_remote::SessionState) -> bool {
    state.has_resumable_activity()
}

fn automatic_codex_backup_profile(
    provider: CodingProvider,
    explicit_provider: bool,
) -> Option<(&'static str, &'static str)> {
    (provider == CodingProvider::Codex && !explicit_provider).then_some(("gpt-6-sol", "xhigh"))
}

/// The model a fresh session pins when the user did not pass `--model`.
/// Only OpenCode defers to its running server rather than a static catalog.
fn default_model_for_provider(provider: CodingProvider) -> Option<String> {
    match provider {
        CodingProvider::Codex => Some(borg_provider::codex_product_model().to_string()),
        CodingProvider::Claude => Some(borg_provider::claude_product_model().to_string()),
        CodingProvider::Gemini => Some(borg_provider::gemini_product_model().to_string()),
        CodingProvider::Kimi => Some(borg_provider::kimi_product_model().to_string()),
        CodingProvider::Glm => Some(borg_provider::glm_product_model().to_string()),
        CodingProvider::Qwen => Some(borg_provider::qwen_product_model().to_string()),
        CodingProvider::Grok => Some(borg_provider::grok_product_model().to_string()),
        CodingProvider::Muse => Some(borg_provider::muse_product_model().to_string()),
        CodingProvider::OpenRouter => Some(borg_provider::openrouter_product_model().to_string()),
        // No pinned default: the gateway fronts every vendor on it, and a
        // guessed id would fail the first call instead of asking.
        CodingProvider::Vercel => None,
        CodingProvider::OpenAiCompatible => std::env::var("BORG_OPENAI_COMPATIBLE_MODEL")
            .ok()
            .filter(|model| !model.trim().is_empty()),
        // The Anthropic API lane has no pinned default: this code cannot
        // confirm which Claude model ids the account can reach, and inventing
        // one would fail on the first call instead of asking. The operator
        // names the model, and the picker lists what the host discovered.
        CodingProvider::Anthropic => None,
        CodingProvider::OpenCode => None,
    }
}

/// When this session was last actually worked in.
///
/// `sessions.updated_at` orders the SQL listing, but it tracks every durable
/// write, including the host bookkeeping that never touches the conversation.
/// Cold storage and archival still want that physical clock, so the resume
/// paths re-order on the projection's activity clock instead of changing what
/// `updated_at` means.
fn session_activity_order(state: &borg_remote::SessionState) -> Option<DateTime<Utc>> {
    state.activity_at.or(state.started_at)
}

/// Most recently worked-in first, so "the session I had open last night" is the
/// one at the top rather than whichever session a shutdown sweep stamped last.
fn sort_sessions_by_activity(summaries: &mut [borg_remote::SessionSummary]) {
    summaries.sort_by(|left, right| {
        session_activity_order(&right.state)
            .cmp(&session_activity_order(&left.state))
            .then_with(|| right.session_id.cmp(&left.session_id))
    });
}

/// `/cd` choices: directories of recently active sessions, then every visible
/// directory in the home folder, where repositories usually live.
async fn directory_options(
    store: &dyn SessionStore,
    current_dir: &Path,
    recent_directory_limit: usize,
) -> Result<Vec<DirectoryOption>> {
    let mut summaries = store.list_sessions(10_000).await?;
    sort_sessions_by_activity(&mut summaries);
    let mut recent: Vec<PathBuf> = Vec::new();
    for summary in &summaries {
        if recent.len() >= recent_directory_limit {
            break;
        }
        let Some(configuration) = summary.state.configuration.as_ref() else {
            continue;
        };
        if session_has_resumable_activity(&summary.state)
            && configuration.cwd != current_dir
            && !recent.contains(&configuration.cwd)
            && configuration.cwd.is_dir()
        {
            recent.push(configuration.cwd.clone());
        }
    }
    let mut home_directories = Vec::new();
    if let Some(home) = dirs::home_dir() {
        for entry in fs::read_dir(&home)
            .with_context(|| format!("cannot list {}", home.display()))?
            .flatten()
        {
            let path = entry.path();
            if !entry.file_name().to_string_lossy().starts_with('.') && path.is_dir() {
                home_directories.push(path);
            }
        }
    }
    home_directories.sort_by_key(|path| path.to_string_lossy().to_lowercase());
    Ok(recent
        .into_iter()
        .map(|path| DirectoryOption { path, recent: true })
        .chain(home_directories.into_iter().map(|path| DirectoryOption {
            path,
            recent: false,
        }))
        .collect())
}

/// `/cd` arguments accept `~`, absolute paths, and paths relative to the
/// session's directory.
fn resolve_directory_argument(argument: &str, cwd: &Path) -> PathBuf {
    let expanded = match argument.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => dirs::home_dir()
            .map(|home| home.join(rest.trim_start_matches('/')))
            .unwrap_or_else(|| PathBuf::from(argument)),
        _ => PathBuf::from(argument),
    };
    cwd.join(expanded)
}

async fn latest_session_id_in_directory(
    sessions_dir: &Path,
    store: &dyn SessionStore,
    current_dir: &Path,
) -> Result<Option<Uuid>> {
    fs::create_dir_all(sessions_dir)?;
    let mut summaries = store.list_sessions(10_000).await?;
    sort_sessions_by_activity(&mut summaries);
    Ok(summaries
        .into_iter()
        .find(|session| {
            session_has_resumable_activity(&session.state)
                && session
                    .state
                    .configuration
                    .as_ref()
                    .is_some_and(|configuration| configuration.cwd == current_dir)
        })
        .map(|session| session.session_id))
}

async fn recent_session_options(
    sessions_dir: &Path,
    store: &dyn SessionStore,
    current: Uuid,
    current_dir: &Path,
    limit: usize,
) -> Result<Vec<ResumeSessionOption>> {
    fs::create_dir_all(sessions_dir)?;
    let mut summaries = store.list_sessions(10_000).await?;
    sort_sessions_by_activity(&mut summaries);
    let session_ids = summaries
        .iter()
        .filter(|summary| session_has_resumable_activity(&summary.state))
        .map(|summary| summary.session_id)
        .collect::<Vec<_>>();
    let summaries = summaries
        .into_iter()
        .map(|summary| (summary.session_id, summary.state))
        .collect::<HashMap<_, _>>();
    let mut current_directory = Vec::new();
    let mut all_directories = Vec::new();
    for id in session_ids
        .into_iter()
        .filter(|session| *session != current)
    {
        let Some(state) = summaries.get(&id) else {
            continue;
        };
        if state
            .configuration
            .as_ref()
            .is_some_and(|configuration| configuration.cwd == current_dir)
        {
            current_directory.push(id);
        } else {
            all_directories.push(id);
        }
    }
    let current_limit =
        if limit >= 2 && !current_directory.is_empty() && !all_directories.is_empty() {
            limit - 1
        } else {
            limit
        };
    let mut selected = current_directory
        .into_iter()
        .take(current_limit)
        .map(|id| (id, true))
        .collect::<Vec<_>>();
    let remaining = limit.saturating_sub(selected.len());
    selected.extend(
        all_directories
            .into_iter()
            .take(remaining)
            .map(|id| (id, false)),
    );

    let mut options = Vec::with_capacity(selected.len());
    for (id, current_directory) in selected {
        let state = &summaries[&id];
        let first_prompt = state
            .first_prompt
            .clone()
            .unwrap_or_else(|| "No user prompt recorded".to_string());
        let last_prompt = state
            .latest_prompt
            .clone()
            .unwrap_or_else(|| first_prompt.clone());
        let latest_response = state.latest_response.clone();
        let primary_preview = latest_response
            .clone()
            .unwrap_or_else(|| last_prompt.clone());
        let (cwd, model) = state
            .configuration
            .as_ref()
            .map(|configuration| {
                (
                    Some(configuration.cwd.display().to_string()),
                    configuration.model.clone(),
                )
            })
            .unwrap_or_default();
        let started_at = state.started_at;
        let updated_at = state.activity_at;
        let timestamp = updated_at
            .or(started_at)
            .map(|time| {
                time.with_timezone(&Local)
                    .format("%b %-d %H:%M")
                    .to_string()
            })
            .unwrap_or_else(|| "Unknown time".to_string());
        let label = [
            Some(timestamp),
            state
                .imported_from
                .as_ref()
                .map(|source| format!("from {source}")),
            Some(prompt_summary(
                state
                    .imported_title
                    .as_deref()
                    .or(state.title.as_deref())
                    .unwrap_or(&primary_preview),
                56,
            )),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let mut metadata = vec![
            started_at.map(|time| {
                format!(
                    "**Started:** {}",
                    time.with_timezone(&Local).format("%a %b %-d %H:%M")
                )
            }),
            updated_at.map(|time| {
                format!(
                    "**Last activity:** {}",
                    time.with_timezone(&Local).format("%a %b %-d %H:%M")
                )
            }),
            state
                .imported_from
                .as_ref()
                .map(|source| format!("**Imported from:** {source}")),
            state
                .imported_title
                .as_ref()
                .map(|title| format!("**Original title:** {title}")),
            state.title_usage_tokens.map(|tokens| {
                let model = state
                    .title_model
                    .as_deref()
                    .unwrap_or(borg_remote::DEFAULT_HELPER_MODEL);
                format!("**Title model:** `{model}` · {tokens} tokens")
            }),
            cwd.map(|cwd| format!("**Directory:** `{cwd}`")),
            model.map(|model| format!("**Model:** `{model}`")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        if latest_response.is_some() {
            metadata.push(format!(
                "**Latest prompt:** {}",
                prompt_summary(&last_prompt, 120)
            ));
        } else if last_prompt != first_prompt {
            metadata.push(format!(
                "**Started with:** {}",
                prompt_summary(&first_prompt, 120)
            ));
        }
        // One field per line: a hard break keeps markdown from reflowing the
        // fields into a single paragraph.
        let mut preview = primary_preview;
        if !metadata.is_empty() {
            preview.push_str("\n\n---\n\n");
            preview.push_str(&metadata.join("\\\n"));
        }
        options.push(ResumeSessionOption {
            id,
            label,
            preview,
            current_directory,
        });
    }
    Ok(options)
}

fn prompt_summary(value: &str, limit: usize) -> String {
    let plain = MarkdownParser::new(value)
        .filter_map(|event| match event {
            MarkdownEvent::Text(text)
            | MarkdownEvent::Code(text)
            | MarkdownEvent::InlineMath(text)
            | MarkdownEvent::DisplayMath(text) => Some(text.into_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ");
    let compact = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() > limit {
        format!("{}…", compact.chars().take(limit).collect::<String>())
    } else {
        compact
    }
}

async fn recent_tui_history(
    store: &dyn SessionStore,
    session_id: Uuid,
    latest_sequence: u64,
) -> Result<ResumeBootstrapHistory> {
    let after = latest_sequence.saturating_sub(RICH_TUI_HISTORY_PAGE_SIZE as u64);
    let (mut events, mut messages) = tokio::try_join!(
        store.events_after(session_id, after, RICH_TUI_HISTORY_PAGE_SIZE),
        store.recent_messages_until(session_id, latest_sequence, 8),
    )?;
    events.retain(|event| event.sequence <= latest_sequence);
    messages.retain(|event| event.sequence <= latest_sequence);
    // Indexed conversation rows keep the latest reply visible even when a
    // long tool/subagent tail fills the entire event page. They are sparse:
    // paging must continue from the contiguous page, not the first message.
    merge_tui_history_page(&mut events, messages);
    Ok(ResumeBootstrapHistory {
        events,
        page_before: after.saturating_add(1),
    })
}

async fn complete_tui_history(
    store: &dyn SessionStore,
    session_id: Uuid,
    latest_sequence: u64,
) -> Result<ResumeBootstrapHistory> {
    let mut events = store.read(session_id).await?;
    events.retain(|event| event.sequence <= latest_sequence);
    let page_before = events
        .first()
        .map_or(latest_sequence.saturating_add(1), |event| event.sequence);
    Ok(ResumeBootstrapHistory {
        events,
        page_before,
    })
}

fn coalesced_transcript_event(kind: &SessionEventKind) -> bool {
    match kind {
        SessionEventKind::Message {
            actor: EventActor::User | EventActor::Assistant,
            ..
        }
        | SessionEventKind::ReasoningDelta { .. }
        | SessionEventKind::MessageDelta { .. }
        | SessionEventKind::ReasoningTextDelta { .. } => true,
        SessionEventKind::ProviderEvent { kind, .. } => matches!(
            kind.as_str(),
            "action/preparing" | "action/generation_status" | "tool_call_started"
        ),
        _ => false,
    }
}

#[derive(Debug)]
struct ResumeBootstrapHistory {
    events: Vec<SessionEvent>,
    page_before: u64,
}

fn retire_superseded_live_events(live: &mut LiveEventQueue, durable: &SessionEventKind) {
    if durable.clears_live_turn_state() {
        live.clear();
        return;
    }
    match durable {
        SessionEventKind::ReasoningBlockCompleted { reasoning_id } => {
            let completed = *reasoning_id;
            live.retain(|event| {
                !matches!(
                    &event.kind,
                    SessionEventKind::ReasoningBlockDelta { reasoning_id, .. }
                        | SessionEventKind::ReasoningBlockSnapshot { reasoning_id, .. }
                        if *reasoning_id == completed
                )
            });
        }
        SessionEventKind::ReasoningCompleted | SessionEventKind::ToolStarted { .. } => {
            live.retain(|event| {
                !matches!(
                    &event.kind,
                    SessionEventKind::ReasoningDelta { .. }
                        | SessionEventKind::ReasoningTextDelta { .. }
                        | SessionEventKind::ReasoningBlockDelta { .. }
                        | SessionEventKind::ReasoningBlockSnapshot { .. }
                )
            });
        }
        SessionEventKind::Message {
            message_id,
            actor: EventActor::Assistant,
            status: MessageStatus::Complete | MessageStatus::Failed,
            ..
        } => {
            let completed = *message_id;
            live.retain(|event| {
                !matches!(
                    &event.kind,
                    SessionEventKind::MessageDelta { message_id, .. }
                        | SessionEventKind::Message { message_id, .. }
                        if *message_id == completed
                )
            });
        }
        _ => {}
    }
}

fn remember_streamed_history_event(history: &mut Vec<SessionEvent>, event: &SessionEvent) {
    if event.sequence == 0 {
        return;
    }
    // Resume can seed coalesced live snapshots after the durable prefix.
    // Keep later durable rows before those sequence-zero snapshots so a
    // lazy-page rebuild after the stream ends retains the newest reply.
    let index =
        history.partition_point(|loaded| loaded.sequence > 0 && loaded.sequence < event.sequence);
    history.insert(index, event.clone());
}

fn merge_tui_history_page(history: &mut Vec<SessionEvent>, older: Vec<SessionEvent>) {
    let mut seen_ids = HashSet::new();
    let mut seen_sequences = HashSet::new();
    let mut merged = Vec::with_capacity(history.len() + older.len());
    for event in older.into_iter().chain(std::mem::take(history)) {
        let unseen = if event.sequence > 0 {
            seen_sequences.insert(event.sequence)
        } else {
            seen_ids.insert(event.id)
        };
        if unseen {
            merged.push(event);
        }
    }
    merged.sort_by_key(|event| (event.sequence == 0, event.sequence));
    *history = merged;
}

async fn older_tui_history(
    store: &dyn SessionStore,
    session_id: Uuid,
    mut before_sequence: u64,
) -> Result<Vec<SessionEvent>> {
    while let Some(after_sequence) = older_tui_history_after(before_sequence) {
        let limit = older_tui_history_limit(before_sequence, after_sequence);
        let older = store
            .events_after(session_id, after_sequence, limit)
            .await?
            .into_iter()
            .filter(|event| event.sequence < before_sequence)
            .collect::<Vec<_>>();
        if !older.is_empty() {
            return Ok(older);
        }
        // Journal cleanup can leave whole sequence windows empty.
        before_sequence = after_sequence.saturating_add(1);
    }
    Ok(Vec::new())
}

/// One older page of a child's own events; inherited parent events are the
/// director's history, not the child's.
async fn older_child_history(
    store: &dyn SessionStore,
    child_id: Uuid,
    mut before_sequence: u64,
) -> Result<Vec<SessionEvent>> {
    let inherited = store.inherited_event_count(child_id).await?;
    loop {
        let after =
            inherited.max(before_sequence.saturating_sub(CHILD_HISTORY_TAIL_EVENTS as u64 + 1));
        let limit = usize::try_from(before_sequence.saturating_sub(after.saturating_add(1)))
            .unwrap_or(CHILD_HISTORY_TAIL_EVENTS)
            .min(CHILD_HISTORY_TAIL_EVENTS);
        if limit == 0 {
            return Ok(Vec::new());
        }
        let older = store
            .events_after(child_id, after, limit)
            .await?
            .into_iter()
            .filter(|event| event.sequence < before_sequence)
            .collect::<Vec<_>>();
        if !older.is_empty() {
            return Ok(older);
        }
        before_sequence = after.saturating_add(1);
    }
}

fn older_tui_history_after(before_sequence: u64) -> Option<u64> {
    (before_sequence > 1)
        .then(|| before_sequence.saturating_sub(RICH_TUI_HISTORY_PAGE_SIZE as u64 + 1))
}

fn older_tui_history_limit(before_sequence: u64, after_sequence: u64) -> usize {
    usize::try_from(before_sequence.saturating_sub(after_sequence.saturating_add(1)))
        .unwrap_or(RICH_TUI_HISTORY_PAGE_SIZE)
        .min(RICH_TUI_HISTORY_PAGE_SIZE)
}

fn child_pending_approval_ids(events: &[SessionEvent]) -> HashMap<Uuid, String> {
    let mut pending = HashMap::new();
    for event in events {
        let SessionEventKind::SubagentActivity {
            agent,
            event: Some(child_event),
            ..
        } = &event.kind
        else {
            continue;
        };
        match &child_event.kind {
            SessionEventKind::ApprovalRequested { approval_id, .. } => {
                pending.insert(agent.session_id, approval_id.clone());
            }
            SessionEventKind::ApprovalResolved { approval_id, .. }
                if pending
                    .get(&agent.session_id)
                    .is_some_and(|current| current == approval_id) =>
            {
                pending.remove(&agent.session_id);
            }
            _ => {}
        }
    }
    pending
}

/// Mirrors the root-turn predicate used for `set_turn_active`.
fn subagent_is_working(status: SubagentStatus) -> bool {
    matches!(
        status,
        SubagentStatus::Starting | SubagentStatus::Running | SubagentStatus::WaitingForApproval
    )
}

fn working_subagent_ids(agents: &[SubagentSnapshot]) -> HashSet<Uuid> {
    agents
        .iter()
        .filter(|agent| subagent_is_working(agent.status))
        .map(|agent| agent.session_id)
        .collect()
}

fn latest_subagent_snapshots(events: &[SessionEvent]) -> Vec<SubagentSnapshot> {
    let mut latest = HashMap::new();
    for event in events {
        if let SessionEventKind::SubagentActivity { agent, .. } = &event.kind {
            latest.insert(agent.session_id, agent.clone());
        }
    }
    let mut agents = latest.into_values().collect::<Vec<_>>();
    agents.sort_by(|left, right| left.task_name.cmp(&right.task_name));
    agents
}

fn subagent_state_from_history(
    events: &[SessionEvent],
) -> (Vec<SessionEvent>, Vec<SubagentSnapshot>) {
    let team_history = events
        .iter()
        .filter(|event| matches!(&event.kind, SessionEventKind::SubagentActivity { .. }))
        .cloned()
        .collect::<Vec<_>>();
    let team_snapshots = latest_subagent_snapshots(&team_history);
    (team_history, team_snapshots)
}

fn seed_terminal_subagent_threads(
    terminal: &mut BorgTerminal,
    agents: &[SubagentSnapshot],
    histories: &HashMap<Uuid, Vec<SessionEvent>>,
) {
    terminal.seed_team_roster(agents);
    for (child_id, events) in histories {
        terminal.seed_child_history(*child_id, events);
    }
    terminal.finish_child_history_hydration();
}

/// Children seeded at resume, and the event tail each child view loads. A
/// subagent can author tens of thousands of events; replaying whole journals
/// for a large team froze resume for minutes.
const EAGER_CHILD_HISTORY_LIMIT: usize = 8;
const CHILD_HISTORY_TAIL_EVENTS: usize = 1024;

async fn load_subagent_thread_state(
    store: &dyn SessionStore,
    sessions_dir: &Path,
    session_id: Uuid,
) -> Result<(
    Vec<SessionEvent>,
    Vec<SubagentSnapshot>,
    HashMap<Uuid, Vec<SessionEvent>>,
)> {
    let team_history = store.team_roster(session_id).await?;
    let mut team_snapshots = latest_subagent_snapshots(&team_history);
    reconcile_subagent_snapshots(store, sessions_dir, &mut team_snapshots).await;
    // A large team hydrates one bounded tail per child. Run those reads with
    // bounded concurrency instead of one round trip at a time: a session with
    // two dozen subagents otherwise serialises dozens of store queries behind
    // each other before the team panel can leave its hydrating state.
    // Resume work must not grow with the team: only the most recently active
    // working children are seeded. Every other child loads its tail on focus.
    let mut working: Vec<_> = team_snapshots
        .iter()
        .filter(|agent| subagent_is_working(agent.status))
        .collect();
    working.sort_by_key(|agent| std::cmp::Reverse(agent.updated_at));
    let child_histories = futures_util::stream::iter(
        working
            .iter()
            .take(EAGER_CHILD_HISTORY_LIMIT)
            .map(|agent| agent.session_id)
            .collect::<Vec<_>>(),
    )
    .map(|child_id| async move { (child_id, child_authored_history(store, child_id).await) })
    .buffer_unordered(SUBAGENT_HYDRATION_CONCURRENCY)
    .fold(
        HashMap::new(),
        |mut histories, (child_id, result)| async move {
            match result {
                Ok(events) => {
                    histories.insert(child_id, events);
                }
                Err(store_error) => {
                    tracing::warn!(
                        child_session_id = %child_id,
                        %store_error,
                        "could not load subagent transcript history"
                    );
                }
            }
            histories
        },
    )
    .await;
    Ok((team_history, team_snapshots, child_histories))
}

async fn reconcile_subagent_snapshots(
    store: &dyn SessionStore,
    sessions_dir: &Path,
    agents: &mut [SubagentSnapshot],
) {
    // Parent SubagentActivity is a durable mirror, not the child's status
    // authority. A crash can happen after the child journals Stopped but
    // before the parent mirrors it. Resolve the child ledger before the
    // hydrated roster is exposed so it cannot advertise stale work. The reads
    // are independent per child, so issue them with bounded concurrency and
    // apply the results in roster order.
    let states = futures_util::stream::iter(
        agents
            .iter()
            .map(|agent| agent.session_id)
            .collect::<Vec<_>>(),
    )
    .map(|child_id| async move { (child_id, store.state(child_id).await.ok()) })
    .buffer_unordered(SUBAGENT_HYDRATION_CONCURRENCY)
    .collect::<HashMap<_, _>>()
    .await;
    for agent in agents {
        if let Some(Some(state)) = states.get(&agent.session_id) {
            reconcile_subagent_snapshot(agent, state);
        }
        reconcile_dormant_subagent_snapshot(sessions_dir, agent);
    }
}

fn reconcile_subagent_snapshot(agent: &mut SubagentSnapshot, state: &SessionState) {
    if let Some(status) = state.status {
        agent.status = match status {
            SessionStatus::Starting => SubagentStatus::Starting,
            SessionStatus::Running => SubagentStatus::Running,
            SessionStatus::WaitingForApproval => SubagentStatus::WaitingForApproval,
            SessionStatus::Ready | SessionStatus::Completed => SubagentStatus::Ready,
            SessionStatus::Failed => SubagentStatus::Failed,
            SessionStatus::Stopped => SubagentStatus::Stopped,
        };
        agent.detail = state.status_detail.clone();
    }
    if let Some(updated_at) = state.activity_at {
        agent.updated_at = updated_at;
    }
    agent.final_text = state.latest_response.clone();
    agent.usage.input_tokens = state.usage.input_tokens;
    agent.usage.output_tokens = state.usage.output_tokens;
    agent.usage.total_tokens = state.usage.total_tokens;
    agent.usage.context_tokens = state.usage.context_tokens;
    agent.usage.cost_microusd = state.usage.cost_microusd;
}

fn reconcile_dormant_subagent_snapshot(sessions_dir: &Path, agent: &mut SubagentSnapshot) {
    if !matches!(
        agent.status,
        SubagentStatus::Starting | SubagentStatus::Running
    ) {
        return;
    }
    let path = sessions_dir
        .join("subagents")
        .join(format!("{}.lock", agent.session_id));
    if let Ok(Some(writer)) = SessionWriterLease::try_acquire(&path) {
        drop(writer);
        agent.status = SubagentStatus::Ready;
        agent.detail = Some("Paused with the parent session; follow up to wake".to_string());
    }
}

/// Return only the child's authored events for presentation. Forked session
/// storage can project a director prefix into a child session so the provider
/// retains its execution context, but that prefix must not be shown as if it
/// were the child's conversation. The child composer still receives the
/// director's task through the child session's own initial prompt.
async fn child_authored_history(
    store: &dyn SessionStore,
    child_id: Uuid,
) -> Result<Vec<SessionEvent>> {
    let inherited = store.inherited_event_count(child_id).await?;
    let latest = store.state(child_id).await?.latest_sequence;
    let after = inherited.max(latest.saturating_sub(CHILD_HISTORY_TAIL_EVENTS as u64));
    store
        .events_after(child_id, after, CHILD_HISTORY_TAIL_EVENTS)
        .await
}

async fn recent_sessions_summary(
    sessions_dir: &Path,
    store: &dyn SessionStore,
    current: Uuid,
    current_dir: &Path,
) -> Result<String> {
    let sessions = recent_session_options(sessions_dir, store, current, current_dir, 8).await?;
    if sessions.is_empty() {
        return Ok(
            "No other saved Borg sessions. Use /resume <session-id> or /resume --last.".to_string(),
        );
    }
    Ok(format!(
        "Recent Borg sessions:\n{}\nUse /resume <session-id> or /resume --last.",
        sessions
            .into_iter()
            .map(|session| format!("  {}", session.label))
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

async fn print_recent_sessions(
    sessions_dir: &Path,
    store: &dyn SessionStore,
    current: Uuid,
    current_dir: &Path,
) -> Result<()> {
    println!(
        "\n  {}\n",
        recent_sessions_summary(sessions_dir, store, current, current_dir).await?
    );
    Ok(())
}

fn tui_refresh_rate(default: u64) -> u64 {
    refresh_rate_from_env("BORG_TUI_FPS", default)
}

fn tui_streaming_refresh_rate(default: u64) -> u64 {
    refresh_rate_from_env("BORG_TUI_STREAMING_FPS", default)
}

fn refresh_rate_from_env(variable: &str, default: u64) -> u64 {
    std::env::var(variable)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(default)
        .clamp(MIN_TUI_FPS, MAX_TUI_FPS)
}

fn tui_frame_interval(fps: u64) -> std::time::Duration {
    std::time::Duration::from_nanos(1_000_000_000 / fps.clamp(MIN_TUI_FPS, MAX_TUI_FPS))
}

fn responsive_tui_frame_interval(
    fps: u64,
    streaming_fps: u64,
    last_draw: std::time::Duration,
    interaction_frame: bool,
    streaming_frame: bool,
) -> std::time::Duration {
    let base = tui_frame_interval(if streaming_frame { streaming_fps } else { fps });
    base.max(if interaction_frame {
        last_draw
    } else {
        last_draw.saturating_mul(if streaming_frame {
            STREAMING_DRAW_COST_MULTIPLIER
        } else {
            3
        })
    })
    .min(MAX_RENDER_BACKOFF_INTERVAL)
}

fn should_wake_stream_burst(
    previous_text_at: Option<tokio::time::Instant>,
    now: tokio::time::Instant,
) -> bool {
    previous_text_at.is_none_or(|previous| now.duration_since(previous) >= STREAM_BURST_IDLE_GAP)
}

/// `/sleep lid|idle|off`, plus `on`/`off` for backwards compatibility where
/// `on` keeps the current lid preference.
fn parse_sleep_setting(value: &str, current_lid: bool) -> Option<(bool, bool)> {
    match value.trim().to_ascii_lowercase().as_str() {
        "lid" => Some((true, true)),
        "idle" => Some((true, false)),
        "on" | "true" | "1" => Some((true, current_lid)),
        "off" | "false" | "0" => Some((false, false)),
        _ => None,
    }
}

fn sleep_setting_label(enabled: bool, lid: bool) -> &'static str {
    match (enabled, lid) {
        (true, true) => "on, even with the lid closed",
        (true, false) => "on, idle sleep only",
        (false, _) => "off",
    }
}

fn sleep_setting_notice(enabled: bool, lid: bool, status: LidSleepStatus) -> String {
    let label = sleep_setting_label(enabled, lid);
    let caveat = match (enabled && lid, status) {
        (true, LidSleepStatus::Unsupported) if cfg!(target_os = "windows") => {
            " · lid-close override is not available on this platform"
        }
        (true, LidSleepStatus::NoLid) => " · this Mac has no lid, so only idle sleep applies",
        (true, LidSleepStatus::NeedsAuthorization) => {
            " · lid-close override needs the one-time admin authorization"
        }
        (true, LidSleepStatus::OnBattery) => " · lid-close override pauses while on battery",
        _ => "",
    };
    format!("Keep machine awake while Borg works: {label}{caveat}")
}

fn parse_speed_action(line: &str) -> Option<SessionConfigAction> {
    if line == "/ultrafast" {
        return Some(SessionConfigAction::SetUltrafast { enabled: true });
    }
    if let Some(value) = line.strip_prefix("/ultrafast ") {
        return parse_on_off(value).map(|enabled| SessionConfigAction::SetUltrafast { enabled });
    }
    let value = line.strip_prefix("/fast ")?.trim();
    if value == "ultrafast" {
        Some(SessionConfigAction::SetUltrafast { enabled: true })
    } else {
        parse_on_off(value).map(|enabled| SessionConfigAction::SetFast { enabled })
    }
}

fn parse_on_off(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some(true),
        "off" | "false" | "0" => Some(false),
        _ => None,
    }
}

fn apply_response_streaming(
    streaming: ResponseStreaming,
    editor_preferences: &mut EditorPreferences,
    editor_preferences_tx: &mpsc::UnboundedSender<EditorPreferences>,
    terminal: &mut BorgTerminal,
) {
    editor_preferences.presentation.response_streaming = streaming;
    dispatch_editor_preferences_save(editor_preferences_tx, editor_preferences);
    terminal.set_response_streaming(streaming);
    terminal.set_notice(match streaming {
        ResponseStreaming::Paragraph => "Replies appear a finished paragraph at a time",
        ResponseStreaming::Token => "Replies appear token by token",
    });
}

fn parse_tool_click_behavior(value: &str) -> Option<ToolClickBehavior> {
    match value.trim().to_ascii_lowercase().as_str() {
        "fullscreen" | "full-screen" | "inspect" => Some(ToolClickBehavior::Fullscreen),
        "inline" | "in-place" => Some(ToolClickBehavior::Inline),
        _ => None,
    }
}

fn tool_click_behavior_label(behavior: ToolClickBehavior) -> &'static str {
    match behavior {
        ToolClickBehavior::Fullscreen => "in fullscreen",
        ToolClickBehavior::Inline => "inline",
    }
}

fn parse_diff_expansion(value: &str) -> Option<DiffExpansionPolicy> {
    match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "expanded" | "on" => Some(DiffExpansionPolicy::Expanded),
        "collapsed" | "off" => Some(DiffExpansionPolicy::Collapsed),
        "until-next-action" => Some(DiffExpansionPolicy::UntilNextAction),
        _ => None,
    }
}

fn diff_expansion_label(policy: DiffExpansionPolicy) -> &'static str {
    match policy {
        DiffExpansionPolicy::Expanded => "expanded",
        DiffExpansionPolicy::Collapsed => "collapsed",
        DiffExpansionPolicy::UntilNextAction => "expanded until the next action",
    }
}

fn parse_completion_alert_policy(value: &str) -> Option<CompletionAlertPolicy> {
    match value.trim() {
        "off" => Some(CompletionAlertPolicy::Off),
        "unfocused" => Some(CompletionAlertPolicy::Unfocused),
        "always" => Some(CompletionAlertPolicy::Always),
        _ => None,
    }
}

fn completion_alert_policy_name(policy: CompletionAlertPolicy) -> &'static str {
    match policy {
        CompletionAlertPolicy::Off => "off",
        CompletionAlertPolicy::Unfocused => "when unfocused",
        CompletionAlertPolicy::Always => "always",
    }
}

fn parse_icon_style(value: &str) -> Option<IconStyle> {
    match value.trim().to_ascii_lowercase().as_str() {
        "nerd" | "nerd_font" => Some(IconStyle::NerdFont),
        "unicode" | "emoji" => Some(IconStyle::Unicode),
        _ => None,
    }
}

fn update_transcript_label(
    preferences: &mut EditorPreferences,
    user_label: bool,
    value: &str,
) -> Result<()> {
    let mut candidate = preferences.clone();
    if user_label {
        candidate.transcript.user_label = value.to_string();
    } else {
        candidate.transcript.assistant_label = value.to_string();
    }
    candidate.validate()?;
    *preferences = candidate;
    Ok(())
}

fn update_transcript_color(preferences: &mut EditorPreferences, value: &str) -> Result<()> {
    let mut parts = value.split_whitespace();
    let target = parts.next().unwrap_or_default();
    let color = parts.next().unwrap_or_default();
    anyhow::ensure!(
        !target.is_empty() && !color.is_empty() && parts.next().is_none(),
        "Use /color user-label|user-message|assistant-label|assistant-message #RRGGBB"
    );
    let mut candidate = preferences.clone();
    let destination = match target {
        "user-label" => &mut candidate.transcript.user_label_color,
        "user-message" => &mut candidate.transcript.user_message_color,
        "assistant-label" => &mut candidate.transcript.assistant_label_color,
        "assistant-message" => &mut candidate.transcript.assistant_message_color,
        _ => anyhow::bail!(
            "Unknown colour target. Choose user-label, user-message, assistant-label, or assistant-message"
        ),
    };
    *destination = color.to_ascii_lowercase();
    candidate.validate()?;
    *preferences = candidate;
    Ok(())
}

fn transcript_colors_summary(preferences: &EditorPreferences) -> String {
    format!(
        "Transcript colours · user label {} · user message {} · assistant label {} · assistant message {} · /color TARGET #RRGGBB",
        preferences.transcript.user_label_color,
        preferences.transcript.user_message_color,
        preferences.transcript.assistant_label_color,
        preferences.transcript.assistant_message_color,
    )
}

fn tui_render_interval(frame_interval: std::time::Duration) -> tokio::time::Interval {
    let mut interval =
        tokio::time::interval_at(tokio::time::Instant::now() + frame_interval, frame_interval);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}

fn terminal_needs_activity_tick(status: SessionStatus) -> bool {
    matches!(status, SessionStatus::Starting | SessionStatus::Running)
}

fn terminal_needs_idle_tick(has_expiring_notice: bool, has_blinking_cursor: bool) -> bool {
    has_expiring_notice || has_blinking_cursor
}

fn session_event_needs_immediate_frame(kind: &SessionEventKind) -> bool {
    matches!(kind, SessionEventKind::ToolStarted { .. })
        || matches!(kind, SessionEventKind::ProviderEvent { kind, .. } if kind == "tool_call_started" || kind == "action/preparing")
}

fn session_event_contains_stream_text(kind: &SessionEventKind) -> bool {
    match kind {
        SessionEventKind::Message {
            actor: EventActor::Assistant,
            status: MessageStatus::InProgress | MessageStatus::Complete,
            ..
        }
        | SessionEventKind::MessageDelta { .. }
        | SessionEventKind::ReasoningDelta { .. }
        | SessionEventKind::ReasoningTextDelta { .. } => true,
        SessionEventKind::SubagentActivity {
            event: Some(child_event),
            ..
        } => session_event_contains_stream_text(&child_event.kind),
        _ => false,
    }
}

// Reasoning snapshots retain the start time of the whole block, including
// mirrored child snapshots. Their age is not delivery latency.
fn session_event_has_fresh_timestamp(kind: &SessionEventKind) -> bool {
    match kind {
        SessionEventKind::ReasoningDelta { .. } => false,
        SessionEventKind::SubagentActivity {
            event: Some(child), ..
        } => session_event_has_fresh_timestamp(&child.kind),
        _ => true,
    }
}

fn should_schedule_interaction_frame(
    input_is_interaction: bool,
    event_redraw_needed: bool,
    not_launch_screen: bool,
) -> bool {
    input_is_interaction && event_redraw_needed && not_launch_screen
}

fn spawn_terminal_input() -> mpsc::Receiver<io::Result<String>> {
    let (tx, rx) = mpsc::channel(32);
    std::thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            if tx.blocking_send(line).is_err() {
                break;
            }
        }
    });
    rx
}

async fn recv_terminal_line(
    input: &mut Option<mpsc::Receiver<io::Result<String>>>,
) -> Option<io::Result<String>> {
    match input {
        Some(input) => input.recv().await,
        None => None,
    }
}

async fn recv_terminal_event(
    terminal: &mut Option<BorgTerminal>,
) -> Option<io::Result<TerminalInputEvent>> {
    match terminal {
        Some(terminal) => terminal.next_event().await,
        None => None,
    }
}

fn agent_config_file_signature(path: Option<&Path>) -> Option<(std::time::SystemTime, u64)> {
    let metadata = fs::metadata(path?).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

fn idle_input(line: &str) -> (PromptDelivery, String) {
    let line = normalize_consultation_command(line);
    if let Some(text) = line.strip_prefix("/queue ") {
        return (PromptDelivery::Queue, text.trim().to_string());
    }
    if let Some(text) = line.strip_prefix("/steer ") {
        return (PromptDelivery::Steer, text.trim().to_string());
    }
    (PromptDelivery::Steer, line.to_string())
}

async fn persist_prompt_admission(
    store: &dyn SessionStore,
    session_id: Uuid,
    message_id: Uuid,
    text: &str,
    attachments: &[PathBuf],
    delivery: PromptDelivery,
) -> Result<()> {
    store
        .admit_prompt(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: text.to_string(),
                attachments: attachments.to_vec(),
                status: MessageStatus::Queued,
                delivery: Some(delivery),
            },
        ))
        .await?;
    Ok(())
}

fn running_input(
    line: &str,
    provider: CodingProvider,
    steer_active_turn: bool,
    model: Option<&str>,
) -> (PromptDelivery, String) {
    let line = normalize_consultation_command(line);
    if let Some(text) = line.strip_prefix("/queue ") {
        return (PromptDelivery::Queue, text.trim().to_string());
    }
    if let Some(text) = line.strip_prefix("/steer ") {
        return (
            if provider.supports_active_turn_steer(model) {
                PromptDelivery::Steer
            } else {
                PromptDelivery::Queue
            },
            text.trim().to_string(),
        );
    }
    (
        default_active_delivery(provider, steer_active_turn, model),
        line.to_string(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PersistentSidecar {
    Claude,
    Gpt,
}

impl PersistentSidecar {
    const fn task_name(self) -> &'static str {
        match self {
            Self::Claude => "/root/claude",
            Self::Gpt => "/root/gpt",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Gpt => "GPT",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PersistentSidecarIntent {
    Ensure,
    Clear,
    Rotate {
        model: Option<String>,
        effort: Option<String>,
    },
    Prompt(String),
}

/// Parse explicit direct control of a durable peer. `/claude` and `/gpt`
/// remain deliberately outside this parser: they are friendly aliases that
/// let the active model make a context-aware `consult_peer` call.
fn persistent_sidecar_command(
    line: &str,
) -> Option<Result<(PersistentSidecar, PersistentSidecarIntent)>> {
    borg_ui::parse_peer_command(line).map(|result| {
        result.map(|(target, intent)| {
            let sidecar = match target {
                borg_ui::PeerTarget::Claude => PersistentSidecar::Claude,
                borg_ui::PeerTarget::Gpt => PersistentSidecar::Gpt,
            };
            let intent = match intent {
                borg_ui::PeerIntent::Ensure => PersistentSidecarIntent::Ensure,
                borg_ui::PeerIntent::Clear => PersistentSidecarIntent::Clear,
                borg_ui::PeerIntent::Rotate { model, effort } => {
                    PersistentSidecarIntent::Rotate { model, effort }
                }
                borg_ui::PeerIntent::Prompt(prompt) => PersistentSidecarIntent::Prompt(prompt),
            };
            (sidecar, intent)
        })
    })
}

fn persistent_sidecar_commands(
    session_id: Uuid,
    sidecar: PersistentSidecar,
    intent: &PersistentSidecarIntent,
    message_id: Uuid,
    attachments: &[PathBuf],
    delivery: PromptDelivery,
) -> Vec<HostCommand> {
    let target = match sidecar {
        PersistentSidecar::Claude => borg_ui::PeerTarget::Claude,
        PersistentSidecar::Gpt => borg_ui::PeerTarget::Gpt,
    };
    let intent = match intent {
        PersistentSidecarIntent::Ensure => borg_ui::PeerIntent::Ensure,
        PersistentSidecarIntent::Clear => borg_ui::PeerIntent::Clear,
        PersistentSidecarIntent::Rotate { model, effort } => borg_ui::PeerIntent::Rotate {
            model: model.clone(),
            effort: effort.clone(),
        },
        PersistentSidecarIntent::Prompt(prompt) => borg_ui::PeerIntent::Prompt(prompt.clone()),
    };
    borg_ui::local::peer_host_commands(
        session_id,
        target,
        &intent,
        message_id,
        attachments,
        delivery,
    )
}

fn sidecar_notice(sidecar: PersistentSidecar, intent: &PersistentSidecarIntent) -> String {
    match intent {
        PersistentSidecarIntent::Ensure => format!("{} peer ready", sidecar.label()),
        PersistentSidecarIntent::Clear => format!("Clearing {} peer context", sidecar.label()),
        PersistentSidecarIntent::Rotate { model, effort } => {
            let profile = match (model.as_deref(), effort.as_deref()) {
                (Some(model), Some(effort)) => format!("{model}@{effort}"),
                (Some(model), None) => model.to_string(),
                (None, Some(effort)) => format!("@{effort}"),
                (None, None) => "provider default".to_string(),
            };
            format!("Replacing {} peer with {profile}", sidecar.label())
        }
        PersistentSidecarIntent::Prompt(_) => format!("Sending to {} peer", sidecar.label()),
    }
}

/// `/claude` and `/gpt` are the ergonomic aliases for a primary-agent-driven
/// persistent consultation. `/codex` remains a compatibility alias for an
/// explicit GPT peer consultation; the active model still chooses the useful
/// briefing. Direct sidecar controls are handled before this normalizer.
pub(crate) fn normalize_consultation_command(line: &str) -> String {
    borg_ui::normalize_consultation_command(line)
}

fn director_prompt_command(line: &str) -> Option<Result<String>> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("/director")?;
    if !rest.is_empty()
        && !rest
            .chars()
            .next()
            .is_some_and(|character| character.is_whitespace())
    {
        return None;
    }
    let prompt = rest.trim();
    if prompt.is_empty() {
        Some(Err(anyhow::anyhow!("usage: /director TEXT")))
    } else {
        Some(Ok(prompt.to_string()))
    }
}

fn extension_command_request(
    line: &str,
    commands: &[borg_remote::ExtensionApiCommand],
) -> Result<Option<(String, serde_json::Value)>> {
    let Some(rest) = line.strip_prefix("/ext:") else {
        return Ok(None);
    };
    let (qualified, argument_text) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, ""), |(qualified, arguments)| {
            (qualified, arguments.trim())
        });
    let (extension_id, name) = qualified
        .split_once(':')
        .context("usage: /ext:EXTENSION:COMMAND [JSON_OBJECT|TEXT]")?;
    let command = commands
        .iter()
        .find(|command| command.extension_id == extension_id && command.name == name)
        .with_context(|| format!("extension command /ext:{extension_id}:{name} is not active"))?;
    let arguments = if argument_text.is_empty() {
        serde_json::json!({})
    } else if argument_text.starts_with('{') {
        let value: serde_json::Value = serde_json::from_str(argument_text)
            .context("extension command arguments must be valid JSON")?;
        anyhow::ensure!(
            value.is_object(),
            "extension command arguments must be a JSON object"
        );
        value
    } else {
        serde_json::json!({"arguments": argument_text})
    };
    Ok(Some((
        borg_remote::ExtensionApiSnapshot::command_wire_name(command),
        arguments,
    )))
}

fn director_prompt_delivery(
    active: bool,
    provider: CodingProvider,
    steer_active_turn: bool,
    model: Option<&str>,
) -> PromptDelivery {
    if active {
        default_active_delivery(provider, steer_active_turn, model)
    } else {
        PromptDelivery::Steer
    }
}

fn director_prompt_host_command(
    session_id: Uuid,
    target: Option<Uuid>,
    message_id: Uuid,
    text: String,
    attachments: Vec<PathBuf>,
    delivery: PromptDelivery,
) -> HostCommand {
    if let Some(target) = target {
        HostCommand::Subagent {
            session_id,
            action: SubagentAction::Prompt {
                request_id: Uuid::new_v4(),
                target: target.to_string(),
                message_id,
                text,
                attachments,
                delivery,
            },
        }
    } else {
        HostCommand::Prompt {
            session_id,
            message_id,
            text,
            attachments,
            output_schema: None,
            delivery,
        }
    }
}

fn default_active_delivery(
    provider: CodingProvider,
    steer_active_turn: bool,
    model: Option<&str>,
) -> PromptDelivery {
    if steer_active_turn && provider.supports_active_turn_steer(model) {
        PromptDelivery::Steer
    } else {
        PromptDelivery::Queue
    }
}

/// Whether a session's row may be reclaimed as an empty one when this process
/// stops driving it.
///
/// Reclaiming is for rows nothing will ask for again, so every clause here
/// names something that still wants this row.
///
/// `relaunches_same_session` is the one that bites. The clean exit path hands
/// an id straight back to the outer loop, which re-enters startup, and startup
/// refuses an id whose row has gone -- so a session discarded on its way back
/// in is stranded, and the error is the misleading `does not exist` rather
/// than anything naming the discard. An unsent composer draft reaches that
/// combination on its own: the draft is what triggers the relaunch, while
/// leaving the session with no resumable activity, which is what makes the row
/// look disposable in the first place.
///
/// A detached host is held to the stricter rule that only the user ending the
/// session counts as finished. Its other stops are handoffs and retries that
/// come back to this same id, and it cannot see from here which one it is
/// taking -- the decision is made further down. Keeping an empty row costs a
/// disposable row; reclaiming one that is about to be resumed costs the
/// session. That asymmetry is why this errs toward keeping.
fn should_discard_empty_session(
    session_access: LocalSessionAccess,
    ephemeral: bool,
    is_session_host: bool,
    actor_failed: bool,
    user_requested_exit: bool,
    relaunches_same_session: bool,
) -> bool {
    session_access == LocalSessionAccess::Owned
        && !ephemeral
        && !relaunches_same_session
        && if is_session_host {
            user_requested_exit && !actor_failed
        } else {
            true
        }
}

async fn session_id_if_present(store: &dyn SessionStore, session_id: Uuid) -> Result<Uuid> {
    anyhow::ensure!(
        store.contains_session(session_id).await?,
        "local Borg session {session_id} does not exist"
    );
    Ok(session_id)
}

fn print_history(events: &[SessionEvent]) {
    let mut order = Vec::new();
    let mut messages = HashMap::new();
    for event in events {
        if matches!(
            &event.kind,
            SessionEventKind::Message {
                status: MessageStatus::Queued,
                ..
            }
        ) {
            continue;
        }
        if let SessionEventKind::Message {
            message_id,
            actor,
            text,
            ..
        } = &event.kind
        {
            if *actor == EventActor::System {
                continue;
            }
            if !messages.contains_key(message_id) {
                order.push(*message_id);
            }
            messages.insert(*message_id, (*actor, text.clone()));
        }
    }
    for message_id in order {
        let Some((actor, text)) = messages.remove(&message_id) else {
            continue;
        };
        match actor {
            EventActor::User => println!("\n› {text}"),
            EventActor::Assistant => println!("\n{text}"),
            _ => {}
        }
    }
}

fn print_agent_help() {
    println!(
        r#"
  /settings         open settings
  /import           copy threads and memory from another assistant
  /customize        inspect effective settings and extension authority
  /ask PROFILE TEXT ask another model through its persistent peer thread
  /director TEXT    send a message to the current director thread
  /promote [TARGET] make the focused/default agent the team director
  /main             return to the current director thread
  /claude TEXT      ask the active model to consult its persistent Claude peer
  /gpt TEXT         ask the active model to consult its persistent GPT peer
  /peer PROVIDER    direct peer control; add TEXT, clear, or new MODEL@EFFORT
  /model            choose the model
  /effort           choose reasoning effort
  /followups        choose message delivery: redirect now or wait for this turn to finish
  /refresh          choose terminal refresh rate
  /sleep            keep the machine awake during active turns
  /colors           show transcript colours
  /color TARGET HEX set a transcript colour
  /icons            choose the icon set (nerd or unicode)
  /usage            view account limits and session usage
  /status           alias for /usage
  /clear            clear the conversation context
  /compact          compact the current provider context
  /goal             show the durable session goal
  /goal OBJECTIVE   set the goal and begin working
  /goal pause       pause automatic continuation
  /goal resume      resume automatic continuation
  /goal clear       clear the goal
  /todo             show the durable todo list
  /todo add TEXT    append a pending item
  /todo start ID    mark one item in progress
  /todo done ID     complete an item
  /todo remove ID   remove an item
  /todo clear       clear the list
  /login            reconnect the current provider
  /remote           share this chat in Borg Remote (enrolls the machine if needed)
  /queue TEXT       run after the current turn
  /steer TEXT       steer the active turn when supported; otherwise queue
  /interrupt        stop the current turn and pause its goal
  /quit             end the session
"#
    );
}

pub(crate) fn parse_goal_action(line: &str) -> Result<GoalAction> {
    borg_ui::parse_goal_action(line)
}

// Aggregated timing keeps heavy streams observable without logging every token.
#[derive(Default)]
struct TuiTiming {
    session_id: Uuid,
    started: Option<std::time::Instant>,
    samples: [u64; 7],
    maxima_ms: [u128; 7],
    queue_max: usize,
}

impl TuiTiming {
    /// Typing latency as felt: from the reader seeing the oldest unpainted
    /// key to the frame that shows it, including any wait behind other work.
    fn observe_key_paint(&mut self) {
        if let Some(read_at) = borg_tui::take_unpainted_key_read() {
            self.observe("key_to_paint", read_at.elapsed(), 0);
        }
    }

    fn observe(&mut self, phase: &str, elapsed: std::time::Duration, queued: usize) {
        let index = match phase {
            "event_apply" => 0,
            "stream_age" => 1,
            "key_to_paint" => 2,
            "frame_draw" => 3,
            "immediate_draw" => 4,
            "input_handle" => 5,
            "interaction_draw" => 6,
            _ => return,
        };
        let started = *self.started.get_or_insert_with(std::time::Instant::now);
        self.samples[index] += 1;
        self.maxima_ms[index] = self.maxima_ms[index].max(elapsed.as_millis());
        self.queue_max = self.queue_max.max(queued);
        if started.elapsed() >= std::time::Duration::from_secs(5) {
            tracing::debug!(
                session_id = %self.session_id,
                samples = ?self.samples,
                max_ms = ?self.maxima_ms,
                max_queued_events = self.queue_max,
                "tui stream timing"
            );
            if self.maxima_ms.iter().any(|&ms| ms >= 100) || self.queue_max >= 100 {
                tracing::warn!(
                    session_id = %self.session_id,
                    samples = ?self.samples,
                    max_ms = ?self.maxima_ms,
                    max_queued_events = self.queue_max,
                    "tui latency (event_apply, stream_age, key_to_paint, frame_draw, immediate_draw, input_handle, interaction_draw)"
                );
            }
            *self = Self {
                session_id: self.session_id,
                ..Self::default()
            };
        }
    }
}

fn dispatch_host_command_without_blocking(
    sender: &mpsc::Sender<HostCommand>,
    command: HostCommand,
) -> bool {
    match sender.try_send(command) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(command)) => {
            let sender = sender.clone();
            tokio::spawn(async move {
                let _ = sender.send(command).await;
            });
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

#[derive(Clone, Default)]
struct SessionUsage {
    calls: u64,
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: u64,
    cache_creation_input_tokens: u64,
    total_tokens: u64,
    cost_usd: Option<f64>,
}

impl SessionUsage {
    /// A subagent's totals; its snapshot does not count calls.
    fn from_subagent(usage: &borg_remote::SubagentUsage) -> Self {
        Self {
            calls: 0,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            cache_creation_input_tokens: usage.cache_creation_input_tokens,
            total_tokens: usage.total_tokens,
            cost_usd: usage.cost_microusd.map(|cost| cost as f64 / 1_000_000.0),
        }
    }

    fn from_projection(projected: &borg_remote::SessionUsage) -> Self {
        Self {
            calls: projected.calls,
            input_tokens: projected.input_tokens,
            output_tokens: projected.output_tokens,
            cached_input_tokens: projected.cached_input_tokens,
            cache_creation_input_tokens: projected.cache_creation_input_tokens,
            total_tokens: projected.total_tokens,
            cost_usd: projected.cost_usd,
        }
    }

    fn add(
        &mut self,
        input: u64,
        output: u64,
        cached: u64,
        written: u64,
        total: u64,
        cost: Option<f64>,
    ) {
        self.calls += 1;
        self.input_tokens += input;
        self.output_tokens += output;
        self.cached_input_tokens += cached;
        self.cache_creation_input_tokens += written;
        self.total_tokens += total;
        if let Some(cost) = cost {
            self.cost_usd = Some(self.cost_usd.unwrap_or_default() + cost);
        }
    }
}

/// An explicit `/usage` asks the provider now and waits for the answer. When
/// it refuses, the host's journaled usage stands in, marked stale.
async fn usage_summary(
    provider: CodingProvider,
    session: &SessionUsage,
    journaled: Option<borg_remote::ProviderUsage>,
) -> String {
    let fetched = match provider {
        CodingProvider::Codex => read_codex_account_rate_limits(None)
            .await
            .map(|limits| Some(AccountRateLimits::Codex(limits))),
        CodingProvider::Claude => read_claude_account_rate_limits(None, true)
            .await
            .map(|limits| Some(AccountRateLimits::Claude(limits))),
        // A key-billed plan reports its allowance against the subscription key,
        // so the selected login is what the next turn spends and this command shows. A plan
        // that publishes no quota says so instead of claiming the provider
        // exposes nothing.
        CodingProvider::Gemini => Ok(borg_remote::provider_usage::probe_provider_usage(provider)
            .await
            .map(AccountRateLimits::Host)),
        provider if key_billed_lane(provider) => {
            let accounts = borg_remote::provider_usage::subscription_accounts(provider).await;
            let account = accounts
                .iter()
                .find(|account| account.active)
                .or_else(|| accounts.first());
            Ok(account.map(|account| {
                AccountRateLimits::Host(account.usage.clone().unwrap_or_else(|| {
                    borg_remote::ProviderUsage {
                        availability: borg_remote::ProviderUsageAvailability::Unknown,
                        windows: Vec::new(),
                        detail: Some(
                            account
                                .detail
                                .clone()
                                .unwrap_or_else(|| "no quota reported".to_string()),
                        ),
                        plan: None,
                        banked_reset_count: 0,
                        banked_resets: Vec::new(),
                    }
                }))
            }))
        }
        _ => Ok(None),
    };
    let (limits, error) = match fetched {
        Ok(limits) => (limits, None),
        Err(error) => (
            journaled
                .filter(|usage| !usage.windows.is_empty())
                .map(AccountRateLimits::Host),
            Some(format!("{error:#}")),
        ),
    };
    format_usage_summary(provider, session, limits.as_ref(), error.as_deref())
}

/// Whether `/usage` reads this provider's allowance from its subscription keys
/// rather than from an OAuth login.
fn key_billed_lane(provider: CodingProvider) -> bool {
    matches!(
        provider,
        CodingProvider::OpenCode
            | CodingProvider::Glm
            | CodingProvider::Kimi
            | CodingProvider::Qwen
    )
}

enum AccountRateLimits {
    Codex(CodexAccountRateLimits),
    Claude(ClaudeAccountRateLimits),
    Host(borg_remote::ProviderUsage),
}

fn format_usage_summary(
    provider: CodingProvider,
    session: &SessionUsage,
    limits: Option<&AccountRateLimits>,
    refresh_error: Option<&str>,
) -> String {
    let mut lines = vec![format!("Account limits · {}", provider.label())];
    if provider == CodingProvider::Gemini
        && let Ok(configured) = std::env::var("BORG_ANTIGRAVITY_ACCOUNT_EMAIL")
    {
        let email = configured.trim();
        if email.len() <= 254
            && email.split_once('@').is_some_and(|(local, domain)| {
                !local.is_empty() && !domain.is_empty() && !domain.contains('@')
            })
            && !email
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace())
        {
            lines.push(format!("  {:<16} {email} (configured)", "Email"));
        }
    }
    let unavailable = refresh_error.unwrap_or("Could not read current account limits.");
    match (provider, limits) {
        (CodingProvider::Codex, Some(AccountRateLimits::Codex(limits))) => {
            if let Some(plan) = limits.plan_type.as_deref() {
                lines.push(format!("  {:<16} {}", "Plan", title_case(plan)));
            }
            for (label, window) in [
                ("Primary", limits.primary.as_ref()),
                ("Secondary", limits.secondary.as_ref()),
            ] {
                if let Some(window) = window {
                    append_rate_limit_window(&mut lines, label, window);
                }
            }
            if limits.primary.is_none() && limits.secondary.is_none() {
                lines.push("  No active account limit reported.".to_string());
            }
            if let Some(resets) = limits.banked_resets.as_ref().filter(|r| !r.is_empty()) {
                append_banked_reset_summary_lines(&mut lines, resets, true);
            }
        }
        (CodingProvider::Claude, Some(AccountRateLimits::Claude(limits))) => {
            if let Some(plan) = limits.subscription_type.as_deref() {
                lines.push(format!("  {:<16} {}", "Plan", title_case(plan)));
            }
            if !limits.rate_limits_available {
                lines.push(
                    "  Unavailable      Plan limits do not apply to this account route."
                        .to_string(),
                );
            } else if limits.windows.is_empty() {
                lines.push("  No active account limit reported.".to_string());
            } else {
                let width = limits
                    .windows
                    .iter()
                    .map(|window| window.label.chars().count())
                    .fold(16, usize::max);
                for window in &limits.windows {
                    append_usage_window(
                        &mut lines,
                        width,
                        &window.label,
                        window.used_percent,
                        window.resets_at,
                    );
                }
                if let Some(at) = limits.last_known_at {
                    lines.push(format!(
                        "  {:<16} last known as of {} · Claude could not refresh; retry shortly",
                        "Stale",
                        local_when(at, Utc::now())
                    ));
                }
            }
            if limits.extra_usage_available {
                lines.push("  Extra usage      Available after plan limits.".to_string());
            }
            if let Some(resets) = limits.banked_resets.as_ref().filter(|r| !r.is_empty()) {
                append_banked_reset_summary_lines(&mut lines, resets, true);
            }
        }
        (_, Some(AccountRateLimits::Host(usage))) => {
            let width = usage
                .windows
                .iter()
                .map(|window| window.label.chars().count())
                .fold(16, usize::max);
            if let Some(plan) = usage.plan.as_deref() {
                lines.push(format!("  {:<width$} {}", "Plan", title_case(plan)));
            }
            for window in &usage.windows {
                append_usage_window(
                    &mut lines,
                    width,
                    &window.label,
                    window.used_percent,
                    window.resets_at,
                );
            }
            if usage.banked_reset_count > 0 {
                let summary = borg_provider::banked_resets::BankedResetSummary {
                    available_count: usage.banked_reset_count,
                    usable_count: usage
                        .banked_resets
                        .iter()
                        .filter(|r| r.usable_now)
                        .map(|r| r.resets_left)
                        .sum::<u32>()
                        .max(if usage.banked_resets.is_empty() {
                            usage.banked_reset_count
                        } else {
                            0
                        }),
                    next_expires_at: usage.banked_resets.iter().filter_map(|r| r.expires_at).min(),
                    resets: usage
                        .banked_resets
                        .iter()
                        .map(|r| borg_provider::banked_resets::BankedReset {
                            id: r.id.clone(),
                            program: borg_provider::banked_resets::BankedResetProgram::CodexRateLimitCredit,
                            label: r.label.clone(),
                            resets_left: r.resets_left,
                            expires_at: r.expires_at,
                            clears: r.clears.clone(),
                            usable_now: r.usable_now,
                            reason: r.reason.clone(),
                        })
                        .collect(),
                };
                append_banked_reset_summary_lines(&mut lines, &summary, true);
            }
            if let Some(detail) = usage.detail.as_deref() {
                lines.push(format!("  {:<16} {detail}", ""));
            }
            if let Some(error) = refresh_error {
                lines.push(format!(
                    "  {:<16} last known · refresh failed: {error}",
                    "Stale"
                ));
            }
        }
        (CodingProvider::Codex, None) => {
            lines.push(format!("  Unavailable      {unavailable}"));
            lines.push("  Details          https://chatgpt.com/codex/settings/usage".to_string());
        }
        (CodingProvider::Claude, None) => {
            lines.push(format!("  Unavailable      {unavailable}"));
        }
        _ => {
            lines.push(format!(
                "  Unavailable      Account limits are not exposed by {}.",
                provider.label()
            ));
        }
    }

    lines.extend([String::new(), "Session".to_string()]);
    if session.calls == 0 && session.total_tokens == 0 {
        lines.push(
            "  Usage unavailable No provider token usage was reported for this session."
                .to_string(),
        );
        return lines.join("\n");
    }
    if session.calls > 0 {
        lines.push(format!("  {:<16} {}", "Calls", format_count(session.calls)));
    }
    lines.extend([
        format!(
            "  {:<16} {}",
            "Uncached input",
            format_count(session.input_tokens)
        ),
        format!(
            "  {:<16} {}",
            "Cached input",
            format_count(session.cached_input_tokens)
        ),
        format!(
            "  {:<16} {}",
            "Cache writes",
            format_count(session.cache_creation_input_tokens)
        ),
        format!(
            "  {:<16} {}",
            "Output tokens",
            format_count(session.output_tokens)
        ),
        format!(
            "  {:<16} {}",
            "Processed tokens",
            format_count(session.total_tokens)
        ),
    ]);
    if matches!(
        provider,
        CodingProvider::Codex | CodingProvider::Claude | CodingProvider::Gemini
    ) {
        lines.push("  Processed tokens include cache reads and writes; output includes reasoning. Account allowance is reported separately above.".to_string());
    }
    if let Some(cost) = session.cost_usd {
        lines.push(format!("  {:<16} ${cost:.4}", "Estimated cost"));
    }
    lines.join("\n")
}

fn indent_usage_summary(summary: &str) -> String {
    summary
        .lines()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn append_rate_limit_window(lines: &mut Vec<String>, label: &str, window: &CodexRateLimitWindow) {
    lines.push(format!(
        "  {:<16} {}",
        window_label(label, window.window_duration_mins),
        rate_limit_bar(window.used_percent)
    ));
    if let Some(resets_at) = window.resets_at
        && let Some(reset) = Utc.timestamp_opt(resets_at, 0).single()
    {
        lines.push(format!(
            "  {:<16} resets {}",
            "",
            reset_text(reset, Utc::now())
        ));
    }
}

/// `width` is the label column, widened to the longest label of the block so
/// a long model name does not push its bar out of line.
fn append_usage_window(
    lines: &mut Vec<String>,
    width: usize,
    label: &str,
    used_percent: u8,
    resets_at: Option<DateTime<Utc>>,
) {
    lines.push(format!(
        "  {label:<width$} {}",
        rate_limit_bar(used_percent)
    ));
    if let Some(reset) = resets_at {
        lines.push(format!(
            "  {:<width$} resets {}",
            "",
            reset_text(reset, Utc::now())
        ));
    }
}

/// When `at` falls, in local time: the day and clock time within the coming
/// week, otherwise the date.
fn local_when(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    use chrono::Datelike;
    let local = at.with_timezone(&Local);
    let today = now.with_timezone(&Local);
    let format = match (local.date_naive() - today.date_naive()).num_days() {
        -1 => "yesterday %H:%M",
        0 => "today %H:%M",
        1 => "tomorrow %H:%M",
        2..=6 => "%a %H:%M",
        _ if local.year() == today.year() => "%-d %b",
        _ => "%-d %b %Y",
    };
    local.format(format).to_string()
}

/// How long until a limit resets, then when: "in 6d 3h (Sun 15:00)".
fn reset_text(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let minutes = (at - now).num_minutes();
    let until = match minutes {
        ..=0 => return format!("now ({})", local_when(at, now)),
        1..60 => format!("{minutes}m"),
        60..1_440 => format!("{}h {}m", minutes / 60, minutes % 60),
        _ if minutes % 1_440 < 60 => format!("{}d", minutes / 1_440),
        _ => format!("{}d {}h", minutes / 1_440, minutes % 1_440 / 60),
    };
    format!("in {until} ({})", local_when(at, now))
}

fn window_label(fallback: &str, duration_mins: u64) -> String {
    match duration_mins {
        0 => fallback.to_string(),
        10_080 => "Weekly".to_string(),
        1_440 => "Daily".to_string(),
        300 => "5-hour".to_string(),
        60 => "Hourly".to_string(),
        mins if mins % 1_440 == 0 => format!("{}-day", mins / 1_440),
        mins if mins % 60 == 0 => format!("{}-hour", mins / 60),
        mins => format!("{mins}-minute"),
    }
}

fn rate_limit_bar(used_percent: u8) -> String {
    let left_percent = 100_u8.saturating_sub(used_percent.min(100));
    let filled = usize::from(left_percent) * 20 / 100;
    format!(
        "[{}{}] {left_percent}% left",
        "█".repeat(filled),
        "░".repeat(20 - filled)
    )
}

fn title_case(value: &str) -> String {
    let mut chars = value.chars();
    chars.next().map_or_else(String::new, |first| {
        format!("{}{}", first.to_uppercase(), chars.as_str())
    })
}

fn format_count(value: u64) -> String {
    let raw = value.to_string();
    let mut formatted = String::with_capacity(raw.len() + raw.len() / 3);
    for (index, character) in raw.chars().enumerate() {
        if index > 0 && (raw.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(character);
    }
    formatted
}

/// `/usage` (alias `/status`) with an optional provider name. `Ok(None)` asks
/// for the focused agent's provider.
fn parse_usage_command(line: &str) -> Option<Result<Option<CodingProvider>, String>> {
    let rest = line
        .strip_prefix("/usage")
        .or_else(|| line.strip_prefix("/status"))?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let name = rest.trim();
    if name.is_empty() {
        return Some(Ok(None));
    }
    let provider = CodingProvider::ALL
        .into_iter()
        .find(|provider| {
            provider.config_alias().eq_ignore_ascii_case(name)
                || provider.label().eq_ignore_ascii_case(name)
        })
        .or_else(|| parse_banked_reset_lane(name).map(lane_provider));
    Some(provider.map(Some).ok_or_else(|| {
        format!("Unknown provider \"{name}\". Try /usage codex, /usage claude or /usage gemini.")
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingBankedReset {
    lane: borg_provider::subscriptions::Lane,
    account: String,
    reset_id: Option<String>,
}

enum BankedResetTaskOutcome {
    Prepared {
        pending: Option<PendingBankedReset>,
        card: String,
        notice: Option<String>,
    },
    Redeemed {
        notice: String,
        card: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UsageResetCommand {
    Prepare {
        lane: Option<borg_provider::subscriptions::Lane>,
        account: Option<String>,
    },
    Confirm,
    Cancel,
}

fn parse_banked_reset_lane(token: &str) -> Option<borg_provider::subscriptions::Lane> {
    use borg_provider::subscriptions::Lane;
    match token.trim().to_ascii_lowercase().as_str() {
        "codex" | "gpt" | "openai" | "chatgpt" => Some(Lane::Codex),
        "claude" | "anthropic" => Some(Lane::Claude),
        "gemini" | "google" | "antigravity" | "agy" => Some(Lane::Gemini),
        "opencode" | "opencode-go" => Some(Lane::OpenCode),
        "glm" => Some(Lane::Glm),
        "kimi" => Some(Lane::Kimi),
        "qwen" => Some(Lane::Qwen),
        "grok" => Some(Lane::Grok),
        "muse" => Some(Lane::Muse),
        _ => None,
    }
}

fn parse_usage_reset_command(line: &str) -> Option<UsageResetCommand> {
    let trimmed = line.trim();
    let rest = trimmed
        .strip_prefix("/usage reset")
        .or_else(|| trimmed.strip_prefix("/status reset"))?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let parts: Vec<&str> = rest.split_whitespace().collect();
    match parts.as_slice() {
        [] => Some(UsageResetCommand::Prepare {
            lane: None,
            account: None,
        }),
        ["confirm"] => Some(UsageResetCommand::Confirm),
        ["cancel"] => Some(UsageResetCommand::Cancel),
        [first, rest @ ..] => {
            if let Some(lane) = parse_banked_reset_lane(first) {
                let account = (!rest.is_empty()).then(|| rest.join(" "));
                Some(UsageResetCommand::Prepare {
                    lane: Some(lane),
                    account,
                })
            } else {
                Some(UsageResetCommand::Prepare {
                    lane: None,
                    account: Some(parts.join(" ")),
                })
            }
        }
    }
}

fn append_banked_reset_summary_lines(
    lines: &mut Vec<String>,
    summary: &borg_provider::banked_resets::BankedResetSummary,
    include_hint: bool,
) {
    let now = Utc::now();
    let resets = &summary.resets;
    // What every reset shares is said once, in the heading.
    let shared_clears = resets
        .first()
        .map(|first| &first.clears)
        .filter(|clears| !clears.is_empty() && resets.iter().all(|r| &r.clears == *clears));
    let expiry = |reset: &borg_provider::banked_resets::BankedReset| {
        reset.expires_at.map(|at| local_when(at, now))
    };
    let shared_expiry = resets
        .first()
        .and_then(expiry)
        .filter(|when| resets.iter().all(|r| expiry(r).as_ref() == Some(when)));
    let mut heading = vec![format!("{} available", summary.available_count)];
    if let Some(clears) = shared_clears {
        heading.push(format!("clears {}", clears.join(" + ")));
    }
    if let Some(when) = &shared_expiry {
        heading.push(format!("expires {when}"));
    } else if let Some(at) = summary.next_expires_at {
        heading.push(format!("next expires {}", local_when(at, now)));
    }
    lines.push(format!("  {:<16} {}", "Banked resets", heading.join(" · ")));
    for reset in resets {
        let mut details = vec![reset.label.clone()];
        if reset.resets_left > 1 {
            details.push(format!("{} left", reset.resets_left));
        }
        if shared_clears.is_none() && !reset.clears.is_empty() {
            details.push(format!("clears {}", reset.clears.join(" + ")));
        }
        if shared_expiry.is_none()
            && let Some(when) = expiry(reset)
        {
            details.push(format!("expires {when}"));
        }
        if let Some(reason) = &reset.reason {
            details.push(reason.clone());
        }
        lines.push(format!("  {:<16} • {}", "", details.join(" · ")));
    }
    if include_hint {
        lines.push(format!(
            "  {:<16} Run /usage reset or open Settings › Providers to redeem.",
            ""
        ));
    }
}

async fn prepare_banked_reset(
    lane: borg_provider::subscriptions::Lane,
    account: Option<String>,
) -> BankedResetTaskOutcome {
    if !borg_provider::banked_resets::supports_banked_resets(lane) {
        return BankedResetTaskOutcome::Prepared {
            pending: None,
            card: borg_provider::banked_resets::unsupported_banked_resets_reason(lane),
            notice: None,
        };
    }
    match borg_provider::banked_resets::inspect_lane_resets(lane, account.as_deref()).await {
        Ok((account_name, summary)) => {
            if summary.is_empty() {
                return BankedResetTaskOutcome::Prepared {
                    pending: None,
                    card: format!(
                        "{} · {account_name}\n  No banked resets are available on this account.",
                        lane.label()
                    ),
                    notice: None,
                };
            }
            let mut lines = vec![format!("{} · {account_name}", lane.label())];
            append_banked_reset_summary_lines(&mut lines, &summary, false);
            match borg_provider::banked_resets::select_reset_to_redeem(&summary, None) {
                Ok(chosen) => {
                    lines.push(String::new());
                    if let Some(reset) = &chosen {
                        lines.push(format!("  Next to redeem   {}", reset.label));
                    }
                    lines.push(
                        "  Confirm          Run /usage reset confirm to spend one reset (cannot be undone), or /usage reset cancel."
                            .to_string(),
                    );
                    BankedResetTaskOutcome::Prepared {
                        pending: Some(PendingBankedReset {
                            lane,
                            account: account_name,
                            reset_id: chosen.map(|r| r.id),
                        }),
                        card: lines.join("\n"),
                        notice: Some(
                            "Run /usage reset confirm to redeem, or /usage reset cancel."
                                .to_string(),
                        ),
                    }
                }
                Err(reason) => {
                    lines.push(String::new());
                    lines.push(format!("  Status           {reason}"));
                    BankedResetTaskOutcome::Prepared {
                        pending: None,
                        card: lines.join("\n"),
                        notice: None,
                    }
                }
            }
        }
        Err(error) => BankedResetTaskOutcome::Prepared {
            pending: None,
            card: format!("Could not read {} banked resets: {error:#}", lane.label()),
            notice: None,
        },
    }
}

async fn execute_banked_reset_redemption(
    lane: borg_provider::subscriptions::Lane,
    account: String,
    reset_id: Option<String>,
) -> BankedResetTaskOutcome {
    match borg_provider::banked_resets::redeem_lane_reset(lane, Some(&account), reset_id.as_deref())
        .await
    {
        Ok((account_name, _chosen, result)) => {
            borg_remote::provider_usage::clear_login_dependent_usage_caches().await;
            let accounts =
                borg_remote::provider_usage::subscription_accounts(lane_provider(lane)).await;
            let mut lines = vec![
                format!("{} · {account_name}", lane.label()),
                format!("  Result           {}", result.message),
            ];
            if let Some(updated) = accounts.iter().find(|a| a.name == account_name)
                && let Some(usage) = updated.usage.as_ref()
            {
                let width = usage
                    .windows
                    .iter()
                    .map(|w| w.label.chars().count())
                    .fold(16, usize::max);
                for window in &usage.windows {
                    append_usage_window(
                        &mut lines,
                        width,
                        &window.label,
                        window.used_percent,
                        window.resets_at,
                    );
                }
            }
            BankedResetTaskOutcome::Redeemed {
                notice: result.message,
                card: Some(lines.join("\n")),
            }
        }
        Err(error) => BankedResetTaskOutcome::Redeemed {
            notice: format!("{} banked reset failed: {error:#}", lane.label()),
            card: None,
        },
    }
}

fn parse_todo_action(line: &str, items: &[PlanItem]) -> Result<TodoAction> {
    borg_ui::parse_todo_action(line, items)
}

fn print_todos(items: &[PlanItem]) {
    if items.is_empty() {
        println!("\n  No todo items. Use /todo add TEXT.\n");
        return;
    }
    println!("\n  Todos");
    for item in items {
        let marker = match item.status {
            PlanItemStatus::Pending => "○",
            PlanItemStatus::Blocked => "⊘ blocked ·",
            PlanItemStatus::AwaitingReview => "◇ awaiting review ·",
            PlanItemStatus::InProgress => "◉",
            PlanItemStatus::Completed => "●",
        };
        println!("  {marker} {}  {}", &item.id.to_string()[..8], item.content);
    }
    println!();
}

fn print_goal(goal: Option<&SessionGoal>) {
    let Some(goal) = goal else {
        println!("\n  No goal is set. Use /goal OBJECTIVE to start one.\n");
        return;
    };
    println!(
        "\n  Goal\n  Status: {}\n  Objective: {}\n  Time used: {}\n  Tokens used: {}{}",
        goal_status_label(goal.status),
        goal.objective,
        format_goal_time(live_goal_time_seconds(goal)),
        goal.tokens_used,
        goal.token_budget
            .map(|budget| format!(" / {budget}"))
            .unwrap_or_default(),
    );
    let commands = match goal.status {
        GoalStatus::Active => "/goal pause · /goal clear",
        GoalStatus::Paused | GoalStatus::Blocked | GoalStatus::UsageLimited => {
            "/goal resume · /goal clear"
        }
        GoalStatus::BudgetLimited | GoalStatus::Complete => "/goal OBJECTIVE · /goal clear",
    };
    println!("  Commands: {commands}\n");
}

fn goal_status_label(status: GoalStatus) -> &'static str {
    match status {
        GoalStatus::Active => "active",
        GoalStatus::Paused => "paused",
        GoalStatus::Blocked => "blocked",
        GoalStatus::UsageLimited => "usage limited",
        GoalStatus::BudgetLimited => "limited by budget",
        GoalStatus::Complete => "complete",
    }
}

fn format_goal_time(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = seconds % 86_400 / 3_600;
    let minutes = seconds % 3_600 / 60;
    let seconds = seconds % 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 || days > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 || hours > 0 || days > 0 {
        parts.push(format!("{minutes}m"));
    }
    parts.push(format!("{seconds}s"));
    parts.join(" ")
}

fn live_goal_time_seconds(goal: &SessionGoal) -> u64 {
    if !goal.status.is_active() {
        return goal.time_used_seconds;
    }
    goal.time_used_seconds.saturating_add(
        Utc::now()
            .signed_duration_since(goal.updated_at)
            .num_seconds()
            .max(0) as u64,
    )
}

fn provider_name(provider: CodingProvider) -> &'static str {
    match provider {
        CodingProvider::Codex => "codex",
        CodingProvider::Claude => "claude",
        CodingProvider::Gemini => "gemini",
        CodingProvider::Anthropic => "anthropic",
        CodingProvider::OpenCode => "open-code",
        CodingProvider::Grok => "grok",
        CodingProvider::Muse => "muse",
        CodingProvider::Kimi => "kimi",
        CodingProvider::Glm => "glm",
        CodingProvider::Qwen => "qwen",
        CodingProvider::OpenRouter => "openrouter",
        CodingProvider::Vercel => "vercel",
        CodingProvider::OpenAiCompatible => "openai-compatible",
    }
}

fn permission_name(permission: PermissionMode) -> &'static str {
    match permission {
        PermissionMode::FullAccess => "full-access",
        PermissionMode::Auto => "auto",
        PermissionMode::Manual => "manual",
    }
}

fn live_extension_summary(
    catalog: &crate::extensions::ExtensionCatalog,
    rejected_reload: Option<&str>,
) -> String {
    let mut lines = Vec::new();
    if catalog.extensions.is_empty() {
        lines.push("No Blu extensions installed.".to_string());
    } else {
        for extension in &catalog.extensions {
            let state = if extension.active {
                "active"
            } else {
                extension.reason.as_deref().unwrap_or("inactive")
            };
            lines.push(format!(
                "{} {} · {} · {} · {}",
                extension.id,
                extension.version,
                extension.scope.label(),
                extension.requested_access.label(),
                state,
            ));
        }
    }
    if catalog.has_errors() {
        lines.push(format!(
            "{} invalid package{} isolated · run `borg extensions doctor`",
            catalog.error_count(),
            if catalog.error_count() == 1 { "" } else { "s" },
        ));
    }
    if let Some(error) = rejected_reload {
        lines.push(format!(
            "Last reload rejected; the running revision is unchanged: {error}"
        ));
    }
    let workflow_count = catalog
        .extensions
        .iter()
        .filter(|extension| extension.active)
        .map(|extension| extension.workflows.len())
        .sum::<usize>();
    lines.push(format!(
        "{} active · {} workflows · revision {} · changes apply at the next turn boundary",
        catalog
            .extensions
            .iter()
            .filter(|extension| extension.active)
            .count(),
        workflow_count,
        &catalog.revision[..catalog.revision.len().min(12)],
    ));
    lines.join("\n")
}

fn composer_cursor_label(style: ComposerCursorStyle) -> &'static str {
    match style {
        ComposerCursorStyle::Underline => "underline",
        ComposerCursorStyle::Bar => "bar",
        ComposerCursorStyle::Block => "block",
    }
}

fn live_customization_summary(
    editor: &EditorPreferences,
    agent: &AgentConfig,
    catalog: &crate::extensions::ExtensionCatalog,
) -> String {
    let mut lines = vec![
        format!(
            "layout: margin {} · composer {} rows · footer {}",
            editor.layout.horizontal_margin,
            editor.layout.composer_max_height,
            if editor.layout.show_footer {
                "shown"
            } else {
                "hidden"
            }
        ),
        format!(
            "rendering: {} FPS · edits {} · tools {} · thinking {} · tool clicks {} · action descriptors {} · sweeps {} · cursor {}",
            editor.presentation.refresh_rate_fps,
            diff_expansion_label(editor.presentation.effective_diff_expansion()),
            editor.presentation.auto_expand_tools,
            editor.presentation.auto_expand_thinking,
            tool_click_behavior_label(editor.presentation.tool_click_behavior),
            editor.presentation.action_descriptors,
            editor.presentation.running_sweeps,
            composer_cursor_label(editor.presentation.composer_cursor_style)
        ),
        format!(
            "theme: user {} / {} · assistant {} / {}",
            editor.transcript.user_label_color,
            editor.transcript.user_message_color,
            editor.transcript.assistant_label_color,
            editor.transcript.assistant_message_color
        ),
        format!(
            "alerts: notifications {:?} · sound {:?}",
            editor.interaction.completion_notifications, editor.interaction.completion_sound
        )
        .to_lowercase(),
        format!(
            "commands: {} aliases · keymaps: {} actions",
            agent.commands.aliases.len(),
            agent.keybindings.entries().len()
        ),
    ];
    lines.push(live_extension_summary(catalog, None));
    lines.push(
        "Export/import: `borg customize export|import`; full JSON: `borg customize inspect --json`"
            .to_string(),
    );
    lines.join("\n")
}

fn lsp_support_summary() -> String {
    borg_ui::lsp_support_summary()
}

fn render_event(
    event: &SessionEvent,
    json: bool,
    print: bool,
    rendered: &mut HashMap<Uuid, String>,
) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(event)?);
        return Ok(());
    }
    if print {
        if let SessionEventKind::TurnCompleted {
            final_text, error, ..
        } = &event.kind
        {
            if let Some(error) = error {
                anyhow::bail!("{error}");
            }
            println!("{final_text}");
        }
        return Ok(());
    }
    match &event.kind {
        SessionEventKind::Message {
            message_id,
            actor: EventActor::Assistant,
            text,
            status,
            ..
        } => {
            let prior = rendered.entry(*message_id).or_default();
            let normalized_prior = prior.trim_start();
            let normalized_text = text.trim_start();
            if *status == MessageStatus::Complete
                && !normalized_prior.is_empty()
                && normalized_text.starts_with(normalized_prior)
            {
                // Codex normalizes leading whitespace when it publishes the
                // completed item. Only render text not already streamed.
                print!("{}", &normalized_text[normalized_prior.len()..]);
                io::stdout().flush()?;
            } else if let Some(delta) = text.strip_prefix(prior.as_str()) {
                print!("{delta}");
                io::stdout().flush()?;
            } else {
                print!("\n{text}");
            }
            *prior = text.clone();
        }
        SessionEventKind::ToolStarted { name, input, .. } => {
            println!("\n  ↳ {name} {}", compact_json(input));
        }
        SessionEventKind::ToolCompleted {
            is_error: true,
            output,
            ..
        } => println!("  ! {}", output.lines().next().unwrap_or("tool failed")),
        SessionEventKind::ApprovalRequested {
            title,
            detail,
            command,
            ..
        } => {
            println!("\n  ? {title}\n    {detail}");
            if let Some(command) = command {
                println!("    {command}");
            }
        }
        SessionEventKind::ProviderInteractionRequested {
            title,
            detail,
            payload,
            ..
        } => {
            println!("\n  ? {title}\n    {detail}");
            let options = payload
                .get("questions")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .flat_map(|question| {
                    question
                        .get("options")
                        .and_then(serde_json::Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|option| {
                            option.get("label").and_then(serde_json::Value::as_str)
                        })
                })
                .collect::<Vec<_>>();
            if !options.is_empty() {
                println!("    Options: {}", options.join(" · "));
            }
        }
        SessionEventKind::GoalUpdated { goal } => {
            println!(
                "\n  Goal {} · {} tokens · {}",
                goal_status_label(goal.status),
                goal.tokens_used,
                format_goal_time(live_goal_time_seconds(goal)),
            );
        }
        SessionEventKind::GoalCleared { .. } => println!("\n  Goal cleared"),
        SessionEventKind::ContextCleared => {
            print!("\x1b[2J\x1b[H");
            println!("  Conversation context cleared");
            io::stdout().flush()?;
        }
        SessionEventKind::PlanUpdated { items } | SessionEventKind::PlanProjected { items, .. } => {
            let completed = items
                .iter()
                .filter(|item| item.status == PlanItemStatus::Completed)
                .count();
            println!("\n  Todos {completed}/{} complete", items.len());
        }
        SessionEventKind::SubagentActivity {
            activity,
            agent,
            event: child_event,
        } => {
            if let Some(summary) = crate::terminal_ui::subagent_activity_summary(
                *activity,
                agent,
                child_event.as_deref(),
            ) {
                println!("\n  {summary}");
            }
        }
        SessionEventKind::Error { message } => eprintln!("\n  Error: {message}"),
        _ => {}
    }
    Ok(())
}

fn remote_command_name(command: &HostCommand) -> &'static str {
    match command {
        HostCommand::Launch { .. } => "launch",
        HostCommand::Prompt { delivery, .. } | HostCommand::TeamPrompt { delivery, .. } => {
            match delivery {
                PromptDelivery::Steer => "steer",
                PromptDelivery::Queue => "queue",
            }
        }
        HostCommand::RecallQueuedPrompt { .. } => "recall queued prompt",
        HostCommand::ReplaceRecalledPrompt { .. } => "replace recalled prompt",
        HostCommand::Broadcast { .. } => "team broadcast",
        HostCommand::BroadcastInstances { .. } => "instance broadcast",
        HostCommand::FlushPendingInput { .. } => "flush pending input",
        HostCommand::RecoverPendingInput { .. } => "recover pending input",
        HostCommand::Configure { .. } => "configure",
        HostCommand::Approve { .. } => "approval",
        HostCommand::RespondToProviderInteraction { .. } => "provider interaction response",
        HostCommand::Goal { .. } => "goal",
        HostCommand::Todo { .. } => "todo",
        HostCommand::AgentTodo { .. } => "agent_todo",
        HostCommand::ExtensionCommand { .. } => "extension command",
        HostCommand::Subagent { .. } => "subagent",
        HostCommand::Interrupt { .. } => "interrupt",
        HostCommand::BackgroundAction { .. } => "background action",
        HostCommand::StopWatch { .. } => "stop watch",
        HostCommand::Compact { .. } => "compact",
        HostCommand::ClearContext { .. } => "clear context",
        HostCommand::ReleaseRetainedContext { .. } => "release retained context",
        HostCommand::Stop { .. } => "stop",
        HostCommand::WorkspaceFilesystem { .. } => "workspace filesystem",
        HostCommand::CancelWorkspaceFilesystem { .. } => "cancel workspace filesystem",
        HostCommand::WorkspaceCommand { .. } => "workspace command",
        HostCommand::CancelWorkspaceCommand { .. } => "cancel workspace command",
        HostCommand::ShellCommand { .. } => "shell command",
        HostCommand::OpenTerminal { .. } => "open terminal",
        HostCommand::AgentGoal { .. } => "agent goal",
    }
}

fn compact_json(value: &serde_json::Value) -> String {
    let value = value.to_string();
    if value.chars().count() > 120 {
        format!("{}…", value.chars().take(120).collect::<String>())
    } else {
        value
    }
}

fn cancelled_provider_interaction_response(kind: &str) -> serde_json::Value {
    borg_ui::cancelled_provider_interaction_response(kind)
}

fn provider_interaction_payload_contains_secret(payload: &serde_json::Value) -> bool {
    borg_ui::provider_interaction_contains_secret(payload)
}

fn provider_interaction_response(
    kind: &str,
    payload: &serde_json::Value,
    input: &str,
) -> Result<serde_json::Value> {
    borg_ui::provider_interaction_response(kind, payload, input)
}

fn apply_capture_setting_change(
    capture: &mut borg_ui::preferences::CapturePreferences,
    change: borg_tui::CaptureSettingChange,
) {
    match change {
        borg_tui::CaptureSettingChange::TargetWorkspace(value) => capture.target_workspace = value,
        borg_tui::CaptureSettingChange::ScreenshotDir(value) => capture.screenshot_dir = value,
        borg_tui::CaptureSettingChange::Mode(mode) => capture.mode = mode,
        borg_tui::CaptureSettingChange::HoldButton(button) => capture.hold_button = button,
        borg_tui::CaptureSettingChange::RegionConfirm(confirm) => capture.region_confirm = confirm,
        borg_tui::CaptureSettingChange::MultiframeTarget(target) => {
            capture.multiframe_target = target;
        }
        borg_tui::CaptureSettingChange::MultiframeFps(fps) => capture.multiframe_fps = fps,
        borg_tui::CaptureSettingChange::MultiframeMaxFrames(max) => {
            capture.multiframe_max_frames = max;
        }
        borg_tui::CaptureSettingChange::Dictation(enabled) => capture.dictation = enabled,
        borg_tui::CaptureSettingChange::Sounds(enabled) => capture.sounds = enabled,
        borg_tui::CaptureSettingChange::Notifications(enabled) => capture.notifications = enabled,
        borg_tui::CaptureSettingChange::Hud(enabled) => capture.hud = enabled,
        borg_tui::CaptureSettingChange::ScrollSwitch(mode) => capture.scroll_switch = mode,
        borg_tui::CaptureSettingChange::ContextFile(value) => capture.context_file = value,
        borg_tui::CaptureSettingChange::ContextCommand(value) => capture.context_command = value,
    }
}

#[cfg(test)]
mod tests;
