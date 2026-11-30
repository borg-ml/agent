mod message_body;
mod team_harness;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
#[cfg(unix)]
use std::{fs::Permissions, os::unix::fs::PermissionsExt};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
#[cfg(not(unix))]
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::sync::{Mutex, OnceCell, broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use ts_rs::TS;
use uuid::Uuid;

use crate::persistent_runtime::{PersistentRuntimeRegistry, RuntimeHost};
use crate::workspace::MessageAttachment;
use crate::{
    ApprovalDecision, AtomicWorkClaim, Audience, CodingProvider, DeliveryMode, EventActor,
    HostCommand, HostResourceLimits, LaunchSession, MessageStatus, ModelGoalStatus,
    NewWorkspaceMessage, PromptDelivery, Provenance, SessionConsultationTools, SessionEvent,
    SessionEventKind, SessionGoalToolRequest, SessionGoalTools, SessionStatus, SessionStore,
    SessionTodoToolRequest, SessionTodoTools, SharedWork, StructuredMention, TodoItemUpdate,
    WorkDependency, WorkReview, WorkspaceArtifact, WorkspaceDecision, WorkspaceEvent,
    WorkspaceEventKind, WorkspaceFilesystemOperation, WorkspaceFilesystemOutcome,
    WorkspaceFilesystemRequest, WorkspaceMessageReceipt, WorkspaceReference,
    WorkspaceReviewRequest, WorkspaceStore,
};

// Dropping a runtime request must settle tools it already announced, even
// when cancellation drops the dispatch future before it can return a result.
struct NestedToolCompletion {
    events: mpsc::Sender<SessionEventKind>,
    cancelled: Option<SessionEventKind>,
}

struct PendingShellStartup {
    id: Uuid,
    startups: Arc<RwLock<HashMap<Uuid, CancellationToken>>>,
}

impl Drop for PendingShellStartup {
    fn drop(&mut self) {
        if let Some(ready) = self
            .startups
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id)
        {
            ready.cancel();
        }
    }
}

impl Drop for NestedToolCompletion {
    fn drop(&mut self) {
        if let Some(event) = self.cancelled.take() {
            match self.events.try_send(event) {
                Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
                Err(mpsc::error::TrySendError::Full(event)) => {
                    let events = self.events.clone();
                    tokio::spawn(async move {
                        let _ = events.send(event).await;
                    });
                }
            }
        }
    }
}

pub const DEFAULT_MAX_SUBAGENTS: usize = 16;
const ROOT_MESSAGE_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const RUNTIME_DEFAULT_FILE_BYTES: u64 = 256 * 1024;
const RUNTIME_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const RUNTIME_DEFAULT_COMMAND_TIMEOUT_MS: u64 = 120_000;
pub(crate) const RUNTIME_MAX_COMMAND_TIMEOUT_MS: u64 = 30 * 60 * 1000;
const DEFAULT_PERSISTENT_PEER_CONSULTATION_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MIN_PERSISTENT_PEER_CONSULTATION_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_PERSISTENT_PEER_CONSULTATION_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
const SIDECAR_STOP_TIMEOUT: Duration = Duration::from_secs(30);

fn persistent_peer_consultation_timeout() -> Duration {
    let seconds = std::env::var("BORG_PEER_CONSULTATION_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|seconds| {
            seconds.clamp(
                MIN_PERSISTENT_PEER_CONSULTATION_TIMEOUT.as_secs(),
                MAX_PERSISTENT_PEER_CONSULTATION_TIMEOUT.as_secs(),
            )
        });
    Duration::from_secs(seconds.unwrap_or(DEFAULT_PERSISTENT_PEER_CONSULTATION_TIMEOUT.as_secs()))
}

fn format_timeout(timeout: Duration) -> String {
    let seconds = timeout.as_secs();
    if seconds.is_multiple_of(60) {
        format!("{} minutes", seconds / 60)
    } else {
        format!("{seconds} seconds")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum SubagentStatus {
    Starting,
    Running,
    Ready,
    WaitingForApproval,
    Stopped,
    Failed,
}

impl SubagentStatus {
    fn is_terminal(self) -> bool {
        matches!(self, Self::Stopped | Self::Failed)
    }

    /// Whether this child currently owns one provider-execution slot.
    ///
    /// `Ready` is deliberately non-terminal because the same conversational
    /// worker can accept a follow-up assignment, but an idle ready worker is
    /// not concurrently executing and must not block an unrelated spawn.
    fn consumes_concurrency_slot(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Running | Self::WaitingForApproval
        )
    }
}

/// Canonical worker state. Message/report completion is deliberately separate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum SubagentLifecycle {
    Starting,
    Running,
    WaitingOnWatchers,
    Ready,
    WaitingForApproval,
    Dormant,
    DormantInterrupted,
    Stopped,
    Failed,
}

impl From<SubagentStatus> for SubagentLifecycle {
    fn from(status: SubagentStatus) -> Self {
        match status {
            SubagentStatus::Starting => Self::Starting,
            SubagentStatus::Running => Self::Running,
            SubagentStatus::Ready => Self::Ready,
            SubagentStatus::WaitingForApproval => Self::WaitingForApproval,
            SubagentStatus::Stopped => Self::Stopped,
            SubagentStatus::Failed => Self::Failed,
        }
    }
}

impl From<SubagentLifecycle> for SubagentStatus {
    fn from(lifecycle: SubagentLifecycle) -> Self {
        match lifecycle {
            SubagentLifecycle::Starting => Self::Starting,
            SubagentLifecycle::Running => Self::Running,
            SubagentLifecycle::WaitingForApproval => Self::WaitingForApproval,
            SubagentLifecycle::Stopped => Self::Stopped,
            SubagentLifecycle::Failed => Self::Failed,
            SubagentLifecycle::Ready
            | SubagentLifecycle::WaitingOnWatchers
            | SubagentLifecycle::Dormant
            | SubagentLifecycle::DormantInterrupted => Self::Ready,
        }
    }
}

impl From<SessionStatus> for SubagentLifecycle {
    fn from(status: SessionStatus) -> Self {
        match status {
            SessionStatus::Starting => Self::Starting,
            SessionStatus::Running => Self::Running,
            SessionStatus::Ready | SessionStatus::Completed => Self::Ready,
            SessionStatus::WaitingForApproval => Self::WaitingForApproval,
            SessionStatus::Stopped => Self::Stopped,
            SessionStatus::Failed => Self::Failed,
        }
    }
}

/// Ordering within one child's coordinator projection. Revisions survive in
/// parent activity snapshots; child metadata may supersede them only at a
/// strictly newer child journal sequence, never at an equal watermark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SubagentSourceCursor {
    pub child_sequence: u64,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubagentCounts {
    pub running: usize,
    pub starting: usize,
    /// Ready but parked on live watchers it started: still running work.
    pub waiting: usize,
    pub inactive: usize,
}

impl SubagentCounts {
    fn add_snapshot(&mut self, agent: &SubagentSnapshot, status: SubagentStatus) {
        if status.is_terminal() {
            self.inactive += 1;
            return;
        }
        match agent.lifecycle() {
            SubagentLifecycle::Running => self.running += 1,
            SubagentLifecycle::Starting => self.starting += 1,
            SubagentLifecycle::WaitingOnWatchers => self.waiting += 1,
            _ => self.inactive += 1,
        }
    }

    fn add(&mut self, status: SubagentStatus) {
        match status {
            SubagentStatus::Running => self.running += 1,
            SubagentStatus::Starting => self.starting += 1,
            SubagentStatus::Ready
            | SubagentStatus::WaitingForApproval
            | SubagentStatus::Stopped
            | SubagentStatus::Failed => self.inactive += 1,
        }
    }
}

impl FromIterator<SubagentStatus> for SubagentCounts {
    fn from_iter<T: IntoIterator<Item = SubagentStatus>>(statuses: T) -> Self {
        let mut counts = Self::default();
        for status in statuses {
            counts.add(status);
        }
        counts
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(default)]
#[ts(export)]
pub struct SubagentUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache: Option<crate::PromptCacheObservation>,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub context_tokens: Option<u64>,
    pub cost_microusd: Option<u64>,
    pub cost_basis: String,
    /// None means the cost coverage of an older snapshot is unknown.
    pub cost_complete: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SubagentSnapshot {
    pub session_id: Uuid,
    pub parent_session_id: Uuid,
    pub task_name: String,
    pub status: SubagentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<SubagentLifecycle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SubagentSourceCursor>,
    pub provider: CodingProvider,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Requested mode, not proof the provider accepted priority on a request.
    #[serde(default)]
    pub fast: bool,
    #[serde(default)]
    pub ultrafast: bool,
    #[serde(default)]
    pub desktop: bool,
    pub cwd: PathBuf,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub detail: Option<String>,
    pub final_text: Option<String>,
    #[serde(default)]
    pub usage: SubagentUsage,
    /// The agent whose `interrupt_agent` stopped this child's last turn. Its
    /// next follow-up resumes the child; a stop the human made is not
    /// recorded here and still holds against agent wakes. Journaled with the
    /// snapshot so a parent that restarts can still lift its own interrupt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(skip)]
    pub interrupted_by: Option<Uuid>,
}

impl SubagentSnapshot {
    pub fn lifecycle(&self) -> SubagentLifecycle {
        self.lifecycle
            .unwrap_or_else(|| legacy_lifecycle(self.status, self.detail.as_deref()))
    }

    fn set_lifecycle(&mut self, lifecycle: SubagentLifecycle, detail: Option<String>) {
        self.status = lifecycle.into();
        self.lifecycle = Some(lifecycle);
        self.detail = detail;
    }

    fn transition(
        &mut self,
        lifecycle: SubagentLifecycle,
        detail: Option<String>,
        child_sequence: Option<u64>,
    ) {
        self.set_lifecycle(lifecycle, detail);
        self.advance(child_sequence);
    }

    /// Accept state once, before updating any dependent projection. Equal
    /// revisions are duplicates even when a later delivery has a newer clock.
    pub fn supersedes(&self, current: &Self) -> bool {
        if self.session_id != current.session_id {
            return false;
        }
        match (self.source, current.source) {
            (Some(incoming), Some(current)) => {
                incoming.revision > current.revision
                    && incoming.child_sequence >= current.child_sequence
            }
            _ => self.updated_at >= current.updated_at,
        }
    }

    /// Moves the revision cursor only. `updated_at` is the last real activity
    /// of the child and the roster orders idle agents by it, so bookkeeping
    /// (interrupt records, parking, usage refreshes) must not touch it.
    fn advance(&mut self, child_sequence: Option<u64>) {
        let current = self.source.unwrap_or(SubagentSourceCursor {
            child_sequence: 0,
            revision: 0,
        });
        self.source = Some(SubagentSourceCursor {
            child_sequence: current.child_sequence.max(child_sequence.unwrap_or(0)),
            revision: current
                .revision
                .checked_add(1)
                .expect("subagent revision exhausted")
                .max(child_sequence.unwrap_or(0)),
        });
        self.set_lifecycle(self.lifecycle(), self.detail.clone());
    }

    /// Display text only; lifecycle never depends on this label for new data.
    pub fn waiting_on_watchers(&self) -> Option<String> {
        (self.lifecycle() == SubagentLifecycle::WaitingOnWatchers).then(|| {
            self.detail
                .as_deref()
                .and_then(watcher_wait_label)
                .unwrap_or_else(|| "waiting on watchers".into())
        })
    }
}

/// Compatibility boundary for journals predating explicit lifecycle.
fn legacy_lifecycle(status: SubagentStatus, detail: Option<&str>) -> SubagentLifecycle {
    if status == SubagentStatus::Ready {
        match detail {
            Some(PARKED_MID_TASK | PARKED_STORE_BUSY) => {
                return SubagentLifecycle::DormantInterrupted;
            }
            Some(PARKED_WITH_PARENT) => return SubagentLifecycle::Dormant,
            Some(detail) if watcher_wait_label(detail).is_some() => {
                return SubagentLifecycle::WaitingOnWatchers;
            }
            _ => {}
        }
    }
    status.into()
}

/// Parse the ready detail `Waiting on N watcher(s)[: label, label]` written
/// when a session yields to its watchers.
pub fn watcher_wait_label(detail: &str) -> Option<String> {
    let rest = detail.strip_prefix("Waiting on ")?;
    let (count, rest) = rest.split_once(" watcher(s)")?;
    let count: usize = count.parse().ok()?;
    let jobs = if count == 1 { "job" } else { "jobs" };
    Some(match rest.strip_prefix(": ").filter(|l| !l.is_empty()) {
        Some(labels) => format!("waiting on {count} {jobs}: {labels}"),
        None => format!("waiting on {count} {jobs}"),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum SubagentActivityKind {
    Started,
    Updated,
    Completed,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SubagentActivity {
    Started {
        agent: SubagentSnapshot,
    },
    SessionEvent {
        parent_session_id: Uuid,
        task_name: String,
        event: SessionEvent,
    },
    Stopped {
        agent: SubagentSnapshot,
    },
    Failed {
        agent: SubagentSnapshot,
    },
    Completed {
        agent: SubagentSnapshot,
    },
}

fn snapshot_activity(agent: SubagentSnapshot) -> SubagentActivity {
    match agent.status {
        SubagentStatus::Ready => SubagentActivity::Completed { agent },
        SubagentStatus::Stopped => SubagentActivity::Stopped { agent },
        SubagentStatus::Failed => SubagentActivity::Failed { agent },
        _ => SubagentActivity::Started { agent },
    }
}

#[derive(Debug, Clone)]
pub struct SpawnSubagent {
    pub task_name: String,
    pub message: String,
    pub provider: Option<CodingProvider>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: Option<bool>,
    pub ultrafast: Option<bool>,
    pub desktop: bool,
}

#[derive(Clone)]
struct BluWorkflowToolContext {
    session_id: Uuid,
    root: PathBuf,
    permission: crate::PermissionMode,
    snapshot: Arc<dyn Fn() -> Vec<crate::BluWorkflowDefinition> + Send + Sync>,
    processes: crate::native_process::ProcessManager,
    store: Arc<dyn crate::SessionStore>,
    autonomy: Arc<dyn crate::autonomy::AutonomyStore>,
}

/// One provider-neutral model-tool dispatcher for durable goals and child
/// sessions. Provider adapters should transport this catalog, not implement
/// their own goal or collaboration semantics.
#[derive(Clone)]
pub struct AgentToolDispatcher {
    watches: Option<crate::watch::Watches>,
    desktop_granted: bool,
    watcher_yield_enabled: bool,
    goals: SessionGoalTools,
    todos: SessionTodoTools,
    consultation: Option<SessionConsultationTools>,
    subagents: Option<SubagentCoordinator>,
    subagents_enabled: bool,
    shared_work: Option<SharedWorkToolContext>,
    lsp: crate::LspService,
    provider: CodingProvider,
    actor_session_id: Uuid,
    team_policy: Option<crate::TeamPolicy>,
    self_service: crate::self_service::SelfServiceContext,
    autonomy: Option<Arc<dyn crate::autonomy::AutonomyStore>>,
    /// The journal itself. Held directly rather than derived from `autonomy`:
    /// the two tiers share a database but are separate authorities, and
    /// reaching one through the other tied every holder to a concrete backend.
    journal: Option<Arc<dyn crate::SessionStore>>,
    provider_capabilities: Vec<crate::ProviderCapability>,
    blu_workflows: Option<BluWorkflowToolContext>,
    workflow_processes: crate::native_process::ProcessManager,
    extension_workflows: Arc<RwLock<Vec<crate::BluWorkflowDefinition>>>,
    extension_api: Arc<RwLock<crate::ExtensionApiSnapshot>>,
    runtime_root: PathBuf,
    runtime_permission: crate::PermissionMode,
    tool_approvals: Arc<RwLock<Option<crate::session::SessionToolApprovals>>>,
    secret_requests: Arc<RwLock<Option<crate::sensitive_input::SessionSecretRequests>>>,
    resource_limits: Option<HostResourceLimits>,
    execution_provider: Arc<RwLock<Arc<dyn crate::ExecutionProvider>>>,
    /// Environment for commands the model runs through Borg's shell tools, so
    /// a shell reaches this session with `borg call` and `borg image`.
    command_environment: Arc<RwLock<BTreeMap<String, String>>>,
    /// The running turn's event stream. Calls a command makes through the tool
    /// socket are journaled here as children of that command. Weak, so a
    /// finished turn's stream still closes.
    turn_events: Arc<RwLock<Option<tokio::sync::mpsc::WeakSender<SessionEventKind>>>>,
    /// Where the last `cd` left the shell, so commands carry on there like in
    /// one terminal instead of every command repeating `cd DIR &&`.
    shell_directory: Arc<RwLock<Option<PathBuf>>>,
    shell_startups: Arc<RwLock<HashMap<Uuid, CancellationToken>>>,
    /// Nested AGENTS.md/CLAUDE.md files already handed to the model.
    announced_guidance: Arc<std::sync::Mutex<HashSet<PathBuf>>>,
    /// Where images shown to the user are kept for this session, so the
    /// transcript still renders them after the source file is gone.
    attachment_root: Arc<RwLock<Option<PathBuf>>>,
    persistent_runtimes: PersistentRuntimeRegistry,
    #[cfg(unix)]
    lanes: crate::lane_tools::LaneTools,
    runtime_mcp: Arc<Mutex<RuntimeMcpState>>,
    native_context: Arc<RwLock<Option<Arc<crate::native_context::NativeContext>>>>,
    native_skill_roots: Arc<RwLock<Vec<PathBuf>>>,
    harness_lock: Arc<Mutex<()>>,
    pub(crate) context_editor: crate::model_context::ContextEditor,
    web_search: Option<Arc<dyn borg_search::WebSearchProvider>>,
    /// Whether human or team input is queued behind the running turn. A
    /// blocking `wait_agent` returns on it so the parent answers promptly.
    input_pending: Arc<tokio::sync::watch::Sender<bool>>,
    input_reported: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Default)]
struct RuntimeMcpState {
    base_servers: Option<Vec<borg_provider::mcp::ExternalMcpServer>>,
    extension_servers: Vec<borg_provider::mcp::ExternalMcpServer>,
    configured_servers: Vec<borg_provider::mcp::ExternalMcpServer>,
    runtime: Option<Arc<crate::native_mcp::NativeMcpRuntime>>,
}

fn same_mcp_server(
    left: &borg_provider::mcp::ExternalMcpServer,
    right: &borg_provider::mcp::ExternalMcpServer,
) -> bool {
    left.name == right.name
        && left.command == right.command
        && left.args == right.args
        && left.env == right.env
        && left.allowed_tools == right.allowed_tools
}

fn same_mcp_servers(
    left: &[borg_provider::mcp::ExternalMcpServer],
    right: &[borg_provider::mcp::ExternalMcpServer],
) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| same_mcp_server(left, right))
}

fn effective_mcp_servers(
    state: &RuntimeMcpState,
) -> Result<Vec<borg_provider::mcp::ExternalMcpServer>> {
    let mut names = BTreeSet::new();
    let mut servers: Vec<borg_provider::mcp::ExternalMcpServer> = Vec::new();
    let base = state.base_servers.as_deref().unwrap_or(&[]);
    for server in base.iter().chain(&state.extension_servers) {
        ensure!(
            !server.name.trim().is_empty(),
            "runtime MCP server name is empty"
        );
        if !names.insert(server.name.clone()) {
            let existing = servers
                .iter()
                .find(|candidate| candidate.name == server.name)
                .expect("duplicate MCP name has an existing server");
            ensure!(
                same_mcp_server(existing, server),
                "runtime MCP server `{}` was configured with conflicting definitions",
                server.name
            );
            continue;
        }
        servers.push(server.clone());
    }
    Ok(servers)
}

#[derive(Debug)]
pub struct AgentToolServer {
    #[cfg(unix)]
    socket_path: PathBuf,
    #[cfg(not(unix))]
    tcp_addr: std::net::SocketAddr,
    #[cfg(not(unix))]
    token: String,
    provider: CodingProvider,
    subagents_enabled: bool,
    consultation_enabled: bool,
    desktop_enabled: bool,
    shared_work_enabled: bool,
    web_search_enabled: bool,
    watcher_yield_enabled: bool,
    extension_tool_names: Vec<String>,
    team_policy: Option<crate::TeamPolicy>,
    cancel: CancellationToken,
}

#[derive(Clone)]
pub(crate) struct SharedWorkToolContext {
    store: Arc<dyn WorkspaceStore>,
    workspace_id: Uuid,
    participant_id: Uuid,
}

impl SharedWorkToolContext {
    async fn resolve_work_assignee(&self, target: Option<&str>) -> Result<Option<Uuid>> {
        let Some(target) = target else {
            return Ok(None);
        };
        let id = if target == "self" {
            self.participant_id
        } else {
            Uuid::parse_str(target).context("assignee must be self or a participant UUID")?
        };
        anyhow::ensure!(
            self.store
                .workspace_roster(self.workspace_id, self.participant_id)
                .await?
                .iter()
                .any(|entry| entry.participant.id == id),
            "assignee is not a workspace participant"
        );
        Ok(Some(id))
    }

    pub(crate) fn new(
        store: Arc<dyn WorkspaceStore>,
        workspace_id: Uuid,
        participant_id: Uuid,
    ) -> Self {
        Self {
            store,
            workspace_id,
            participant_id,
        }
    }
}

impl AgentToolServer {
    pub async fn start(
        runtime_dir: impl Into<PathBuf>,
        session_id: Uuid,
        dispatcher: AgentToolDispatcher,
    ) -> Result<Self> {
        #[cfg(unix)]
        {
            Self::start_unix(runtime_dir.into(), session_id, dispatcher).await
        }
        #[cfg(not(unix))]
        {
            Self::start_loopback(runtime_dir.into(), session_id, dispatcher).await
        }
    }

    #[cfg(unix)]
    async fn start_unix(
        runtime_dir: PathBuf,
        session_id: Uuid,
        dispatcher: AgentToolDispatcher,
    ) -> Result<Self> {
        let runtime_dir = runtime_dir.join("agent-tools");
        std::fs::create_dir_all(&runtime_dir)?;
        std::fs::set_permissions(&runtime_dir, Permissions::from_mode(0o700))
            .with_context(|| format!("failed to secure {}", runtime_dir.display()))?;
        let socket_path = agent_tool_socket_path(&runtime_dir, session_id)?;
        if socket_path.exists() {
            std::fs::remove_file(&socket_path)?;
        }
        let listener = UnixListener::bind(&socket_path)
            .with_context(|| format!("failed to bind {}", socket_path.display()))?;
        std::fs::set_permissions(&socket_path, Permissions::from_mode(0o600))
            .with_context(|| format!("failed to secure {}", socket_path.display()))?;
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let cleanup_path = socket_path.clone();
        let provider = dispatcher.provider;
        let subagents_enabled = dispatcher.subagents_enabled;
        let consultation_enabled = true;
        let desktop_enabled = true;
        let shared_work_enabled = dispatcher.shared_work.is_some();
        let web_search_enabled = dispatcher.web_search.is_some();
        let watcher_yield_enabled = dispatcher.watcher_yield_enabled;
        let extension_tool_names = dispatcher.extension_tool_names();
        let team_policy = dispatcher.team_policy.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    accepted = listener.accept() => accepted,
                    _ = server_cancel.cancelled() => break,
                };
                let Ok((stream, _)) = accepted else { break };
                let dispatcher = dispatcher.clone();
                tokio::spawn(serve_agent_tool_connection(
                    stream,
                    dispatcher,
                    None,
                    server_cancel.clone(),
                ));
            }
            let _ = std::fs::remove_file(cleanup_path);
            dispatcher
                .persistent_runtimes
                .stop_session(dispatcher.actor_session_id)
                .await;
        });
        Ok(Self {
            socket_path,
            provider,
            subagents_enabled,
            consultation_enabled,
            desktop_enabled,
            shared_work_enabled,
            web_search_enabled,
            watcher_yield_enabled,
            extension_tool_names,
            team_policy,
            cancel,
        })
    }

    #[cfg(not(unix))]
    async fn start_loopback(
        runtime_dir: PathBuf,
        _session_id: Uuid,
        dispatcher: AgentToolDispatcher,
    ) -> Result<Self> {
        std::fs::create_dir_all(runtime_dir.join("agent-tools"))?;
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("failed to bind local agent tool server")?;
        let tcp_addr = listener.local_addr()?;
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let server_token = token.clone();
        let provider = dispatcher.provider;
        let subagents_enabled = dispatcher.subagents_enabled;
        let consultation_enabled = true;
        let desktop_enabled = true;
        let shared_work_enabled = dispatcher.shared_work.is_some();
        let web_search_enabled = dispatcher.web_search.is_some();
        let watcher_yield_enabled = dispatcher.watcher_yield_enabled;
        let extension_tool_names = dispatcher.extension_tool_names();
        let team_policy = dispatcher.team_policy.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    accepted = listener.accept() => accepted,
                    _ = server_cancel.cancelled() => break,
                };
                let Ok((stream, peer)) = accepted else { break };
                if !peer.ip().is_loopback() {
                    continue;
                }
                tokio::spawn(serve_agent_tool_connection(
                    stream,
                    dispatcher.clone(),
                    Some(server_token.clone()),
                    server_cancel.clone(),
                ));
            }
            dispatcher
                .persistent_runtimes
                .stop_session(dispatcher.actor_session_id)
                .await;
        });
        Ok(Self {
            tcp_addr,
            token,
            provider,
            subagents_enabled,
            consultation_enabled,
            desktop_enabled,
            shared_work_enabled,
            web_search_enabled,
            watcher_yield_enabled,
            extension_tool_names,
            team_policy,
            cancel,
        })
    }

    pub fn external_mcp_server(&self) -> Result<borg_provider::mcp::ExternalMcpServer> {
        let mut env = BTreeMap::new();
        // This value is read back by `borg __agent-mcp`, which parses it with
        // the `CodingProvider` serde impl (snake_case). `catalog_backend()` is a
        // different vocabulary -- kebab-case, for model-catalog lookups -- and
        // its `open-code` / `openrouter` / `openai-compatible` spellings do not
        // deserialize. Sending those made the tool server exit at startup and
        // silently dropped every `mcp__borg_agent__*` tool from the session.
        // Serialize through serde so the two sides cannot drift again.
        env.insert(
            "BORG_AGENT_TOOL_PROVIDER".to_string(),
            serde_json::to_value(self.provider)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .context("provider does not serialize to a string")?,
        );
        #[cfg(unix)]
        env.insert(
            "BORG_AGENT_TOOL_SOCKET".to_string(),
            self.socket_path.display().to_string(),
        );
        #[cfg(not(unix))]
        {
            env.insert("BORG_AGENT_TOOL_TCP".to_string(), self.tcp_addr.to_string());
            env.insert("BORG_AGENT_TOOL_TOKEN".to_string(), self.token.clone());
        }
        Ok(borg_provider::mcp::ExternalMcpServer {
            name: "borg_agent".to_string(),
            command: borg_executable()?.to_string_lossy().into_owned(),
            args: vec!["__agent-mcp".to_string()],
            env,
            allowed_tools: agent_tool_specs_for_surface(
                self.provider,
                ToolSurface {
                    subagents: self.subagents_enabled,
                    shared_work: self.shared_work_enabled,
                    consultation: self.consultation_enabled,
                    desktop: self.desktop_enabled,
                    web_search: self.web_search_enabled,
                    watcher_yield: self.watcher_yield_enabled,
                    ..ToolSurface::director()
                },
                self.team_policy.as_ref(),
            )
            .into_iter()
            .filter_map(|tool| {
                tool["name"]
                    .as_str()
                    .map(|name| format!("mcp__borg_agent__{name}"))
            })
            .chain(self.extension_tool_names.iter().cloned())
            .collect(),
        })
    }
}

pub(crate) fn borg_executable() -> Result<PathBuf> {
    let current = std::env::current_exe().context("failed to locate the Borg executable")?;
    resolve_borg_executable(&current)
}

fn resolve_borg_executable(current: &Path) -> Result<PathBuf> {
    if current.is_file() {
        return Ok(current.to_path_buf());
    }

    // Linux decorates /proc/self/exe with a literal ` (deleted)` suffix after
    // an atomic in-place upgrade. std::env::current_exe() preserves that
    // decoration, so passing it directly to Codex or Claude makes their MCP
    // launcher look for a filename that cannot exist. Prefer the replacement
    // now installed at the original path. This also keeps provider-persisted
    // MCP configuration valid after the old Borg host exits.
    #[cfg(target_os = "linux")]
    if let Some(replacement) = current
        .to_string_lossy()
        .strip_suffix(" (deleted)")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
    {
        tracing::warn!(
            running_executable = %current.display(),
            replacement = %replacement.display(),
            "Borg was upgraded while this host remained active; using the installed replacement for agent MCP"
        );
        return Ok(replacement);
    }

    // A process may also have been launched from a temporary executable that
    // was removed without replacement. The live inode remains executable via
    // procfs for this host's lifetime, which is safer than emitting a broken
    // MCP command and failing the user's turn at provider startup.
    #[cfg(target_os = "linux")]
    {
        let live_executable = PathBuf::from(format!("/proc/{}/exe", std::process::id()));
        if live_executable.is_file() {
            tracing::warn!(
                running_executable = %current.display(),
                live_executable = %live_executable.display(),
                "Borg's launch path is unavailable; using the live executable for agent MCP"
            );
            return Ok(live_executable);
        }
    }

    bail!(
        "Borg cannot expose session tools because its executable is unavailable at {}",
        current.display()
    )
}

impl Drop for AgentToolServer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Deserialize)]
struct AgentToolWireRequest {
    name: String,
    #[serde(default)]
    arguments: Value,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    parent: Option<String>,
}

/// The model wrote the command, and every poll of a running process repeated
/// it -- with the remembered `cd` prefixed -- in its own context. Native and
/// MCP sessions share this result, and the UI names a command from the call.
fn drop_command_echo(result: &mut Value) {
    if let Some(result) = result.as_object_mut() {
        result.remove("command");
    }
}

async fn serve_agent_tool_connection<S>(
    stream: S,
    dispatcher: AgentToolDispatcher,
    expected_token: Option<String>,
    shutdown: CancellationToken,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = BufReader::new(read).lines();
    while let Ok(Some(line)) = tokio::select! {
        biased;
        _ = shutdown.cancelled() => Ok(None),
        line = lines.next_line() => line,
    } {
        let response = match serde_json::from_str::<AgentToolWireRequest>(&line) {
            Ok(request)
                if expected_token
                    .as_ref()
                    .is_some_and(|token| request.token.as_ref() != Some(token)) =>
            {
                json!({ "error": "agent tool authentication failed" })
            }
            Ok(request) if request.name == "__borg_tools" => {
                let specs = if request
                    .arguments
                    .get("provider_surface")
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    Ok(dispatcher.subscription_mcp_specs(
                        request
                            .arguments
                            .get("workspace_tools")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    ))
                } else {
                    dispatcher.catalog_specs().await
                };
                match specs {
                    Ok(specs) => match request.arguments.get("query").and_then(Value::as_str) {
                        Some(query) => {
                            let limit = request
                                .arguments
                                .get("limit")
                                .and_then(Value::as_u64)
                                .unwrap_or(10) as usize;
                            json!({ "result": crate::capability_catalog::search(&specs, query, limit) })
                        }
                        None => json!({ "result": specs }),
                    },
                    Err(error) => json!({ "error": format!("{error:#}") }),
                }
            }
            Ok(request) => {
                let cancel = shutdown.child_token();
                let dispatcher = &dispatcher;
                let request_name = request.name.clone();
                let call_cancel = cancel.clone();
                let call = async move {
                    match request.parent {
                        Some(parent) => {
                            dispatcher
                                .call_from_socket_command(
                                    parent,
                                    &request.name,
                                    request.arguments,
                                    call_cancel,
                                )
                                .await
                        }
                        None => {
                            dispatcher
                                .call_with_workflow_control(
                                    &request.name,
                                    request.arguments,
                                    false,
                                    Some(call_cancel),
                                )
                                .await
                        }
                    }
                };
                tokio::pin!(call);
                tokio::select! {
                    result = &mut call => match result {
                        Ok(result) => json!({ "result": result }),
                        Err(error) => json!({ "error": format!("{error:#}") }),
                    },
                    next = async {
                        tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => Ok(None),
                            next = lines.next_line() => next,
                        }
                    } => {
                        cancel.cancel();
                        // Poll cancellation cleanup before dropping the tool future.
                        if tokio::time::timeout(Duration::from_secs(2), &mut call).await.is_err() {
                            tracing::warn!(tool = %request_name, "agent tool cancellation cleanup timed out");
                        }
                        match next {
                            Ok(Some(_)) => json!({
                                "error": "agent tool connection received a second request before the first completed"
                            }),
                            Ok(None) | Err(_) => return,
                        }
                    }
                }
            }
            Err(error) => json!({ "error": error.to_string() }),
        };
        let response = format!("{response}\n");
        let written = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            written = write.write_all(response.as_bytes()) => written,
        };
        if written.is_err() {
            break;
        }
    }
}

/// Whether an action is itself a wait, so the ten-second grace must not
/// background it.
///
/// `wait_agent` and `await_watchers` park the turn until a child or a watcher
/// has something to say; their contract is one blocking call. Backgrounding
/// them at ten seconds hands the model a watch id instead of news, and a model
/// that reads "running in background" does the obvious thing and calls again:
/// one session parked nine concurrent waits, none of which it could learn from.
/// The capability passthrough can carry either name, so its inner argument
/// decides as well.
fn unbounded_wait(name: &str, arguments: &Value) -> bool {
    let name = if name == "capability" {
        arguments
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(name)
    } else {
        name
    };
    matches!(name, "wait_agent" | "await_watchers")
}

/// An execution-policy flag (`async`, `blocking`). Tools reached without a
/// provider-side schema (routed by name, e.g. `await_watchers`) can carry it
/// as the string "true" / "false" instead of a JSON boolean.
fn policy_flag(value: Option<Value>, name: &str) -> Result<bool> {
    match value {
        None | Some(Value::Bool(false)) => Ok(false),
        Some(Value::Bool(true)) => Ok(true),
        Some(Value::String(text)) if text.eq_ignore_ascii_case("true") => Ok(true),
        Some(Value::String(text)) if text.eq_ignore_ascii_case("false") => Ok(false),
        Some(_) => bail!("{name} must be a boolean"),
    }
}

impl AgentToolDispatcher {
    // The dispatcher deliberately receives each independently disableable
    // service explicitly at its construction boundary.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        goals: SessionGoalTools,
        todos: SessionTodoTools,
        subagents: Option<SubagentCoordinator>,
        lsp: crate::LspService,
        provider: CodingProvider,
        actor_session_id: Uuid,
        subagents_enabled: bool,
        shared_work: Option<SharedWorkToolContext>,
        team_policy: Option<crate::TeamPolicy>,
        cwd: PathBuf,
        consultation: Option<SessionConsultationTools>,
        autonomy: Option<Arc<dyn crate::autonomy::AutonomyStore>>,
        journal: Option<Arc<dyn crate::SessionStore>>,
        provider_capabilities: Vec<crate::ProviderCapability>,
        workflow_snapshot: Option<Arc<dyn Fn() -> Vec<crate::BluWorkflowDefinition> + Send + Sync>>,
        workflow_processes: crate::native_process::ProcessManager,
        permission: crate::PermissionMode,
    ) -> Self {
        Self::new_with_search(
            goals,
            todos,
            subagents,
            lsp,
            provider,
            actor_session_id,
            subagents_enabled,
            shared_work,
            team_policy,
            cwd,
            consultation,
            autonomy,
            journal,
            provider_capabilities,
            workflow_snapshot,
            workflow_processes,
            permission,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_search(
        goals: SessionGoalTools,
        todos: SessionTodoTools,
        subagents: Option<SubagentCoordinator>,
        lsp: crate::LspService,
        provider: CodingProvider,
        actor_session_id: Uuid,
        subagents_enabled: bool,
        shared_work: Option<SharedWorkToolContext>,
        team_policy: Option<crate::TeamPolicy>,
        cwd: PathBuf,
        consultation: Option<SessionConsultationTools>,
        autonomy: Option<Arc<dyn crate::autonomy::AutonomyStore>>,
        journal: Option<Arc<dyn crate::SessionStore>>,
        provider_capabilities: Vec<crate::ProviderCapability>,
        workflow_snapshot: Option<Arc<dyn Fn() -> Vec<crate::BluWorkflowDefinition> + Send + Sync>>,
        workflow_processes: crate::native_process::ProcessManager,
        permission: crate::PermissionMode,
        web_search: Option<Arc<dyn borg_search::WebSearchProvider>>,
    ) -> Self {
        let runtime_root = cwd.clone();
        let execution_provider: Arc<dyn crate::ExecutionProvider> = Arc::new(
            crate::LocalExecutionProvider::with_process_manager(workflow_processes.clone()),
        );
        let extension_workflows = Arc::new(RwLock::new(
            workflow_snapshot
                .as_ref()
                .map(|snapshot| snapshot())
                .unwrap_or_default(),
        ));
        let workflow_state = Arc::clone(&extension_workflows);
        // A Blu workflow needs all three: a definition source, the autonomy
        // tier to journal its job, and the session journal itself. Missing any
        // one of them means workflows are simply unavailable, not degraded.
        let blu_workflows = workflow_snapshot
            .zip(autonomy.clone())
            .zip(journal.clone())
            .map(|((_snapshot, autonomy), journal)| BluWorkflowToolContext {
                session_id: actor_session_id,
                root: cwd.clone(),
                permission,
                snapshot: Arc::new(move || {
                    workflow_state
                        .read()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone()
                }),
                processes: workflow_processes.clone(),
                store: journal,
                autonomy,
            });
        Self {
            watches: None,
            desktop_granted: false,
            watcher_yield_enabled: false,
            journal,
            goals,
            todos,
            consultation,
            subagents,
            subagents_enabled,
            shared_work,
            lsp,
            provider,
            actor_session_id,
            team_policy,
            self_service: crate::self_service::SelfServiceContext::new(cwd),
            autonomy,
            provider_capabilities,
            blu_workflows,
            workflow_processes,
            extension_workflows,
            extension_api: Arc::new(RwLock::new(crate::ExtensionApiSnapshot::default())),
            runtime_root,
            runtime_permission: permission,
            tool_approvals: Arc::new(RwLock::new(None)),
            secret_requests: Arc::new(RwLock::new(None)),
            resource_limits: None,
            execution_provider: Arc::new(RwLock::new(execution_provider)),
            command_environment: Arc::new(RwLock::new(BTreeMap::new())),
            turn_events: Arc::new(RwLock::new(None)),
            shell_directory: Arc::new(RwLock::new(None)),
            shell_startups: Default::default(),
            announced_guidance: Arc::new(std::sync::Mutex::new(HashSet::new())),
            attachment_root: Arc::new(RwLock::new(None)),
            persistent_runtimes: PersistentRuntimeRegistry::default(),
            #[cfg(unix)]
            lanes: crate::lane_tools::LaneTools::default(),
            runtime_mcp: Arc::new(Mutex::new(RuntimeMcpState::default())),
            native_context: Arc::new(RwLock::new(None)),
            native_skill_roots: Arc::new(RwLock::new(Vec::new())),
            harness_lock: Arc::new(Mutex::new(())),
            context_editor: crate::model_context::ContextEditor::default(),
            web_search,
            input_pending: Arc::new(tokio::sync::watch::Sender::new(false)),
            input_reported: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// The lanes/services caller: always this dispatcher's own session, so a
    /// sub-agent never acts with its parent's (or anyone's) leases.
    #[cfg(unix)]
    fn lane_caller(&self) -> crate::lane_tools::Caller {
        crate::lane_tools::Caller {
            participant_id: self
                .shared_work
                .as_ref()
                .map(|context| context.participant_id)
                .unwrap_or(self.actor_session_id),
            session_id: self.actor_session_id,
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_lane_tools(mut self, lanes: crate::lane_tools::LaneTools) -> Self {
        self.lanes = lanes;
        self
    }

    pub(crate) async fn independent_message_targets(&self, targets: &[&str]) -> bool {
        let Some(team) = &self.subagents else {
            return false;
        };
        let table = team.table.lock().await;
        let mut recipients = std::collections::BTreeSet::new();
        for target in targets {
            let Ok(recipient) = table.resolve(target) else {
                return false;
            };
            if !recipients.insert(recipient) {
                return false;
            }
        }
        true
    }

    pub(crate) fn background_action(&self, tool_call_id: &str) {
        if let Some(watches) = &self.watches {
            watches.background_action(tool_call_id);
        }
    }

    pub(crate) fn with_watches(mut self, watches: crate::watch::Watches) -> Self {
        self.watches = Some(watches);
        self
    }

    pub(crate) fn with_desktop(mut self, granted: bool) -> Self {
        self.desktop_granted = granted;
        self
    }

    pub(crate) fn with_watcher_yield(mut self, enabled: bool) -> Self {
        self.watcher_yield_enabled = enabled;
        self
    }

    /// Whether this session has a child that is still starting or running.
    pub(crate) async fn has_working_children(&self) -> bool {
        match &self.subagents {
            Some(subagents) if self.subagents_enabled => {
                subagents.has_working_children(self.actor_session_id).await
            }
            _ => false,
        }
    }

    /// Published by the session loop while input waits for the running turn.
    pub(crate) fn set_input_pending(&self, pending: bool) {
        if !pending {
            self.input_reported.store(false, Ordering::Release);
        }
        self.input_pending.send_if_modified(|current| {
            let changed = *current != pending;
            *current = pending;
            changed
        });
    }

    pub(crate) fn configure_secret_requests(
        &self,
        requests: crate::sensitive_input::SessionSecretRequests,
    ) {
        *self
            .secret_requests
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(requests);
    }

    pub(crate) fn configure_tool_approvals(&self, approvals: crate::session::SessionToolApprovals) {
        *self
            .tool_approvals
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(approvals);
    }

    pub(crate) fn with_resource_limits(mut self, limits: Option<HostResourceLimits>) -> Self {
        self.resource_limits = limits;
        self
    }

    pub(crate) fn configure_execution_provider(&self, provider: Arc<dyn crate::ExecutionProvider>) {
        *self
            .execution_provider
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = provider;
    }

    pub(crate) fn execution_provider(&self) -> Arc<dyn crate::ExecutionProvider> {
        self.execution_provider
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn configure_command_environment(&self, environment: BTreeMap<String, String>) {
        *self
            .command_environment
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = environment;
    }

    fn environment_for_command(&self) -> BTreeMap<String, String> {
        let mut environment = self
            .command_environment
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        // Names this command as the parent of any Borg call it makes, linking
        // back to the outer model tool call when invoked through `call_action`.
        let parent_id =
            crate::watch::action_tool_call_id().unwrap_or_else(|| Uuid::new_v4().to_string());
        environment.insert("BORG_TOOL_CALL_ID".to_string(), parent_id);
        environment
    }

    pub(crate) fn configure_attachment_root(&self, root: PathBuf) {
        *self
            .attachment_root
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(root);
    }

    /// Copy `paths` into the session's attachment store and post them as an
    /// assistant message, which the transcript renders as images.
    async fn show_image(&self, args: ShowImageArgs) -> Result<Value> {
        const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
        ensure!(
            !args.paths.is_empty(),
            "show_image takes at least one image path"
        );
        let root = self
            .attachment_root
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .context("this session has no attachment store")?;
        let base = self
            .shell_directory
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .unwrap_or_else(|| self.runtime_root.clone());
        tokio::fs::create_dir_all(&root)
            .await
            .with_context(|| format!("create attachment store {}", root.display()))?;
        let mut stored = Vec::with_capacity(args.paths.len());
        for path in &args.paths {
            let source = base.join(path);
            let metadata = tokio::fs::metadata(&source)
                .await
                .with_context(|| format!("image not found: {}", source.display()))?;
            ensure!(
                metadata.is_file() && metadata.len() <= MAX_MESSAGE_ATTACHMENT_SOURCE_BYTES,
                "{} is not a regular file of at most 50 MiB",
                source.display()
            );
            let mut bytes = tokio::fs::read(&source)
                .await
                .with_context(|| format!("read {}", source.display()))?;
            if bytes.len() > MAX_IMAGE_BYTES {
                let original = std::mem::take(&mut bytes);
                bytes = tokio::task::spawn_blocking(move || fit_image(&original, MAX_IMAGE_BYTES))
                    .await?
                    .with_context(|| format!("{} is too large to show", source.display()))?;
            }
            let extension = image_extension(&bytes).with_context(|| {
                format!("{} is not a PNG, JPEG, GIF or WebP image", source.display())
            })?;
            let target = root.join(format!("{}.{extension}", Uuid::new_v4()));
            tokio::fs::write(&target, &bytes)
                .await
                .with_context(|| format!("store {}", target.display()))?;
            stored.push(target);
        }
        let events = self
            .turn_events
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .and_then(tokio::sync::mpsc::WeakSender::upgrade)
            .context("show_image is only available during a turn")?;
        let message_id = Uuid::new_v4();
        events
            .send(SessionEventKind::Message {
                message_id,
                actor: EventActor::Assistant,
                text: args.caption.unwrap_or_default(),
                attachments: stored.clone(),
                status: MessageStatus::Complete,
                delivery: None,
            })
            .await
            .map_err(|_| anyhow::anyhow!("the turn ended before the image was shown"))?;
        Ok(json!({ "shown": stored.len(), "message_id": message_id }))
    }

    pub(crate) fn set_turn_events(&self, events: &tokio::sync::mpsc::Sender<SessionEventKind>) {
        *self
            .turn_events
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(events.downgrade());
    }

    async fn call_from_socket_command(
        &self,
        parent: String,
        name: &str,
        arguments: Value,
        disconnect: CancellationToken,
    ) -> Result<Value> {
        let context = self
            .execution_provider()
            .command_context(self.actor_session_id, &parent)
            .await?
            .context("unknown, expired, or cross-session originating command")?;
        let workflow_approved = context.approved;
        let cancellation = context.cancellation.child_token();
        let call = crate::persistent_runtime::with_runtime_host_call_chain(
            context.chain,
            self.call_from_command(
                parent,
                name,
                arguments,
                workflow_approved,
                Some(cancellation.clone()),
            ),
        );
        tokio::pin!(call);
        tokio::select! {
            result = &mut call => result,
            _ = disconnect.cancelled() => {
                cancellation.cancel();
                match tokio::time::timeout(Duration::from_secs(2), &mut call).await {
                    Ok(result) => result,
                    Err(_) => bail!("command SDK request cancellation cleanup timed out"),
                }
            }
        }
    }

    /// A capability called by a running command (`borg call`, or the Python
    /// and Bun clients) under `parent`, the command's `BORG_TOOL_CALL_ID`. It
    /// runs exactly like a model call and is journaled as the command's child.
    pub(crate) async fn call_from_command(
        &self,
        parent: String,
        name: &str,
        arguments: Value,
        workflow_approved: bool,
        cancellation: Option<CancellationToken>,
    ) -> Result<Value> {
        if unbounded_wait(name, &arguments)
            && let Some(watches) = &self.watches
        {
            watches.disable_auto_background(&parent);
        }
        let events = self
            .turn_events
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .and_then(tokio::sync::mpsc::WeakSender::upgrade);
        let tool_call_id = format!("{parent}/{}", Uuid::new_v4());
        if let Some(events) = &events {
            let _ = events
                .send(SessionEventKind::ToolStarted {
                    tool_call_id: tool_call_id.clone(),
                    name: name.to_string(),
                    input: arguments.clone(),
                    input_ref: None,
                    parent_tool_call_id: Some(parent.clone()),
                })
                .await;
        }
        let mut completion = events.as_ref().map(|events| NestedToolCompletion {
            events: events.clone(),
            cancelled: Some(SessionEventKind::ToolCompleted {
                tool_call_id: tool_call_id.clone(),
                output: "Nested tool cancelled with its parent request".into(),
                output_ref: None,
                is_error: true,
                input: None,
                input_ref: None,
                parent_tool_call_id: Some(parent.clone()),
            }),
        });
        let result = self
            .call_action(
                &tool_call_id,
                name,
                arguments,
                workflow_approved,
                cancellation,
            )
            .await;
        if let Some(events) = &events {
            let (output, is_error) = match &result {
                Ok(value) => (value.to_string(), false),
                Err(error) => (format!("{error:#}"), true),
            };
            let _ = events
                .send(SessionEventKind::ToolCompleted {
                    tool_call_id,
                    output,
                    output_ref: None,
                    is_error,
                    input: None,
                    input_ref: None,
                    parent_tool_call_id: Some(parent),
                })
                .await;
        }
        if let Some(completion) = completion.as_mut() {
            completion.cancelled = None;
        }
        result
    }

    /// Borg's shell: `exec` starts a command or drives a running one, and the
    /// native catalog's `exec_command`/`write_stdin` pair splits the same
    /// operations. Every provider's commands run here, so they share one
    /// process registry, journal and cancellation path. The caller has already
    /// applied the session's permission policy.
    pub(crate) async fn shell_tool(
        &self,
        name: &str,
        arguments: Value,
        cancellation: Option<CancellationToken>,
    ) -> Result<Value> {
        let execution_provider = self.execution_provider();
        if let Some(journal) = self.journal.clone() {
            execution_provider
                .recover_session(self.actor_session_id, journal)
                .await?;
        }
        let (command, stdin) = match name {
            "exec" => {
                let args = parse_exec_args(arguments)?;
                match (args.cmd, args.session_id) {
                    (Some(cmd), None) => {
                        ensure!(
                            args.chars.is_none() && args.terminate.is_none(),
                            "exec command calls do not accept `chars` or `terminate`"
                        );
                        let command = RuntimeExecCommandArgs {
                            cmd,
                            workdir: args.workdir,
                            yield_time_ms: args.yield_time_ms,
                            max_output_tokens: args.max_output_tokens,
                            timeout_ms: args.timeout_ms,
                        };
                        (Some(command), None)
                    }
                    (None, Some(session_id)) => {
                        ensure!(
                            args.workdir.is_none() && args.timeout_ms.is_none(),
                            "exec process calls do not accept `workdir` or `timeout_ms`"
                        );
                        let stdin = RuntimeWriteStdinArgs {
                            session_id,
                            chars: args.chars,
                            yield_time_ms: args.yield_time_ms,
                            max_output_tokens: args.max_output_tokens,
                            terminate: args.terminate,
                        };
                        (None, Some(stdin))
                    }
                    _ => bail!("exec requires exactly one of `cmd` or `session_id`"),
                }
            }
            "exec_command" => (Some(serde_json::from_value(arguments)?), None),
            "write_stdin" => (None, Some(serde_json::from_value(arguments)?)),
            other => bail!("{other} is not a shell tool"),
        };
        if let Some(args) = stdin {
            let startup = self
                .shell_startups
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&args.session_id)
                .cloned();
            if let Some(startup) = startup {
                let cancel = cancellation.clone().unwrap_or_default();
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => bail!("shell interaction was cancelled during process startup"),
                    _ = startup.cancelled() => {}
                }
            }
            let mut result = serde_json::to_value(
                execution_provider
                    .write_stdin(crate::ExecutionStdinRequest {
                        owner_session_id: self.actor_session_id,
                        process_id: args.session_id,
                        chars: args.chars,
                        terminate: args.terminate.unwrap_or(false),
                        yield_time_ms: args.yield_time_ms,
                        max_output_tokens: args.max_output_tokens,
                    })
                    .await?,
            )?;
            drop_command_echo(&mut result);
            // Poll results report the tracked shell directory just like starts,
            // not the launcher's root before the command's leading cd.
            let remembered = self
                .shell_directory
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let (Some(directory), Some(result)) = (remembered.as_ref(), result.as_object_mut()) {
                result.insert("cwd".to_string(), json!(directory));
            }
            return Ok(result);
        }
        let args = command.expect("a shell call is a command or a process write");
        ensure!(
            !waits_on_self_matching_pgrep(&args.cmd),
            "Refused: this loop waits on `pgrep -f`, which also matches the shell running \
             this very command (its command line contains the pattern), so it never sees \
             the process exit. \
             Run the awaited command itself in a blocking exec, start it with `async: true` \
             and await its watcher, or wait on a known PID with `tail --pid=PID -f /dev/null`."
        );
        let output_token_limit = self.resource_limits.as_ref().map(|limits| {
            usize::try_from((limits.max_workspace_command_output_bytes / 4).max(1))
                .unwrap_or(usize::MAX)
        });
        let timeout_limit = self
            .resource_limits
            .as_ref()
            .map(|limits| limits.max_workspace_command_timeout_ms)
            .unwrap_or(RUNTIME_MAX_COMMAND_TIMEOUT_MS);
        let sleep_seconds = bare_sleep_seconds(&args.cmd);
        let environment = self.environment_for_command();
        let command_text = args.cmd.clone();
        // An explicit absolute cwd equal to our remembered shell cwd must work
        // exactly like omitting workdir. Keep native root containment for all
        // other explicit paths; this is not admission of arbitrary workdirs.
        let execution_root = {
            let remembered = self
                .shell_directory
                .read()
                .unwrap_or_else(|p| p.into_inner());
            match (args.workdir.as_deref(), remembered.as_ref()) {
                (Some(workdir), Some(current))
                    if Path::new(workdir).is_absolute()
                        && Path::new(workdir).canonicalize().ok().as_ref() == Some(current) =>
                {
                    current.clone()
                }
                _ => self.runtime_root.clone(),
            }
        };
        let (command, shell_directory) = if args.workdir.is_some() {
            (args.cmd, None)
        } else {
            self.in_shell_directory(args.cmd)?
        };
        let action_job_id = crate::watch::action_job_id();
        let mut result = serde_json::to_value(
            execution_provider
                .command(crate::ExecutionCommandRequest {
                    process_id: action_job_id,
                    owner_session_id: self.actor_session_id,
                    root: execution_root,
                    command,
                    workdir: args.workdir,
                    // The action watcher owns foreground timing; expose the
                    // registered process before waiting for its completion.
                    yield_time_ms: if self.watches.is_some() {
                        Some(0)
                    } else {
                        args.yield_time_ms
                    },
                    max_output_tokens: args
                        .max_output_tokens
                        .map(|tokens| {
                            output_token_limit
                                .map(|limit| tokens.min(limit))
                                .unwrap_or(tokens)
                        })
                        .or(output_token_limit),
                    timeout_ms: args
                        .timeout_ms
                        .unwrap_or(RUNTIME_DEFAULT_COMMAND_TIMEOUT_MS)
                        .min(timeout_limit)
                        .clamp(1, RUNTIME_MAX_COMMAND_TIMEOUT_MS),
                    journal: self.journal.clone(),
                    environment,
                    cancellation,
                })
                .await?,
        )?;
        if let Some(job_id) = action_job_id
            && let Some(startup) = self
                .shell_startups
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&job_id)
        {
            startup.cancel();
        }
        drop_command_echo(&mut result);
        let guidance = self.newly_reached_guidance(&command_text, shell_directory.as_deref());
        if let Some(result) = result.as_object_mut() {
            if let Some(directory) = shell_directory {
                result.insert("cwd".to_string(), json!(directory));
            }
            if !guidance.is_empty() {
                result.insert("project_guidance".to_string(), json!(guidance));
            }
        }
        // Measured orchestrators spent hours in `sleep 300; echo waited` while
        // children worked. Not refused, since a timed pause can be legitimate,
        // but pointed at the wait that returns on the child's own progress.
        if sleep_seconds.is_some_and(|seconds| seconds >= 60)
            && self.has_working_children().await
            && let Some(result) = result.as_object_mut()
        {
            result.insert(
                "hint".to_string(),
                json!("Child agents are working. Wait for them with `wait_agent` instead of shell sleeps: one call blocks up to 30 minutes and returns as soon as a child finishes, fails, or messages you."),
            );
        }
        // Without an action watcher, callers need the yielded process snapshot
        // so they can send stdin or continue running code before the shell exits.
        if result["running"] == true && self.watches.is_some() {
            let process_id = Uuid::parse_str(
                result["session_id"]
                    .as_str()
                    .context("running shell has no process id")?,
            )?;
            let owner = self.actor_session_id;
            let attachment_key = crate::native_harness::TOOL_RESULT_ATTACHMENTS_KEY;
            let initial_attachments = result[attachment_key]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let initial_errors = result["attachment_errors"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let execution = async move {
                let mut attachments = initial_attachments;
                let mut attachment_errors = initial_errors;
                loop {
                    let snapshot = execution_provider
                        .write_stdin(crate::ExecutionStdinRequest {
                            owner_session_id: owner,
                            process_id,
                            chars: None,
                            terminate: false,
                            yield_time_ms: Some(30_000),
                            max_output_tokens: None,
                        })
                        .await?;
                    let running = snapshot.running;
                    let mut outcome = serde_json::to_value(snapshot)?;
                    if let Some(images) = outcome[attachment_key].as_array() {
                        attachments.extend(images.iter().cloned());
                    }
                    if let Some(errors) = outcome["attachment_errors"].as_array() {
                        attachment_errors.extend(errors.iter().cloned());
                    }
                    if !running {
                        if !attachments.is_empty() {
                            outcome[attachment_key] = Value::Array(attachments);
                        }
                        outcome["attachment_errors"] = Value::Array(attachment_errors);
                        drop_command_echo(&mut outcome);
                        return Ok::<Value, anyhow::Error>(outcome);
                    }
                }
            };
            let mut completed: Value = execution.await?;
            completed["cwd"] = result["cwd"].clone();
            result
                .as_object_mut()
                .unwrap()
                .extend(completed.as_object().unwrap().clone());
        }
        Ok(result)
    }

    /// AGENTS.md/CLAUDE.md files in directories this command worked in or
    /// named, below the workspace root (whose chain the prompt already has),
    /// that the model has not been given yet in this session.
    fn newly_reached_guidance(&self, command: &str, directory: Option<&Path>) -> String {
        let Ok(root) = self.runtime_root.canonicalize() else {
            return String::new();
        };
        let base = directory.map_or_else(|| root.clone(), Path::to_path_buf);
        let mut reached = vec![base.clone()];
        for word in command.split_whitespace().take(64) {
            let word = word.trim_matches(|character| "\"'();|&<>".contains(character));
            if word.is_empty() || word.starts_with('-') {
                continue;
            }
            let Ok(path) = base.join(word).canonicalize() else {
                continue;
            };
            reached.push(if path.is_dir() {
                path
            } else {
                path.parent().map_or(path.clone(), Path::to_path_buf)
            });
        }
        let mut announced = self
            .announced_guidance
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut blocks = String::new();
        for directory in reached {
            let Ok(relative) = directory.strip_prefix(&root) else {
                continue;
            };
            let mut current = root.clone();
            for component in relative.components() {
                current.push(component);
                if !announced.insert(current.clone()) {
                    continue;
                }
                for (path, content) in
                    crate::native_context::guidance_files(&current).unwrap_or_default()
                {
                    blocks.push_str(&crate::native_context::guidance_block(&path, &content));
                }
            }
        }
        blocks.trim_start().to_string()
    }

    /// Run `command` where the last `cd` left the shell, and remember where a
    /// leading `cd DIR` of its own goes. Returns the command to run and the
    /// directory it starts in, when that is not the workspace root.
    fn in_shell_directory(&self, command: String) -> Result<(String, Option<PathBuf>)> {
        let mut remembered = self
            .shell_directory
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current = remembered.clone();
        if let Some(directory) = &current {
            // A source-only worktree may have been retired since the last
            // command. An explicit absolute cd is a complete recovery path;
            // do not prepend the now-missing directory ahead of that command.
            if !directory.is_dir()
                && let Some((target, _)) = crate::tool_presentation::split_leading_cd(&command)
                && Path::new(&target).is_absolute()
                && let Ok(target) = Path::new(&target).canonicalize()
                && target.is_dir()
            {
                *remembered = Some(target.clone());
                return Ok((command, Some(target)));
            }
            ensure!(
                directory.is_dir(),
                "Remembered shell directory {} no longer exists; supply an existing explicit workdir before running commands",
                directory.display()
            );
        }
        let run = match &current {
            Some(directory) => format!(
                "cd '{}' && {command}",
                directory.display().to_string().replace('\'', "'\\''")
            ),
            None => command.clone(),
        };
        if let Some((target, _)) = crate::tool_presentation::split_leading_cd(&command) {
            let target = match target.strip_prefix('~') {
                Some(rest) => std::env::var_os("HOME")
                    .map(|home| PathBuf::from(home).join(rest.trim_start_matches('/')))
                    .unwrap_or_else(|| PathBuf::from(target)),
                None => PathBuf::from(target),
            };
            let base = current.clone().unwrap_or_else(|| self.runtime_root.clone());
            if let Ok(directory) = base.join(target).canonicalize()
                && directory.is_dir()
            {
                *remembered = Some(directory.clone());
                return Ok((run, Some(directory)));
            }
        }
        Ok((run, current))
    }

    /// The catalog served to a provider CLI over MCP. `workspace_tools` adds
    /// Borg's shell and file-mutation tools for a CLI whose own built-in tools
    /// are disabled, so that Borg executes every command and edit.
    pub fn mcp_specs(&self, workspace_tools: bool) -> Vec<Value> {
        self.mcp_specs_for_role(workspace_tools, self.is_director())
    }

    pub(crate) fn subscription_mcp_specs(&self, workspace_tools: bool) -> Vec<Value> {
        self.mcp_specs_for_role(workspace_tools, true)
    }

    fn mcp_specs_for_role(&self, workspace_tools: bool, director: bool) -> Vec<Value> {
        let mut specs = self.specs_for_role(director);
        if workspace_tools {
            let mut workspace = vec![exec_tool_spec()];
            workspace.extend(file_mutation_tool_specs());
            add_action_metadata(&mut workspace);
            specs.extend(workspace);
        }
        specs
    }

    /// Configure the external MCP grant for the session without starting any
    /// child process yet. The persistent runtime starts its MCP clients only
    /// when code explicitly calls `borg.mcp(...)`, so ordinary sessions do
    /// not pay for unused integrations.
    pub(crate) async fn configure_runtime_mcp(
        &self,
        servers: Vec<borg_provider::mcp::ExternalMcpServer>,
    ) -> Result<()> {
        let mut state = self.runtime_mcp.lock().await;
        if let Some(existing) = &state.base_servers {
            ensure!(
                same_mcp_servers(existing, &servers),
                "runtime MCP base grant cannot change after session startup"
            );
        } else {
            state.base_servers = Some(servers);
        }
        let effective = effective_mcp_servers(&state)?;
        if !same_mcp_servers(&state.configured_servers, &effective) {
            state.runtime = None;
            state.configured_servers = effective;
        }
        Ok(())
    }

    pub(crate) async fn configure_runtime_mcp_extensions(
        &self,
        servers: Vec<borg_provider::mcp::ExternalMcpServer>,
    ) -> Result<()> {
        let mut state = self.runtime_mcp.lock().await;
        state.extension_servers = servers;
        let effective = effective_mcp_servers(&state)?;
        if !same_mcp_servers(&state.configured_servers, &effective) {
            state.runtime = None;
            state.configured_servers = effective;
        }
        Ok(())
    }

    pub(crate) async fn native_mcp_runtime(
        &self,
    ) -> Result<Arc<crate::native_mcp::NativeMcpRuntime>> {
        let mut state = self.runtime_mcp.lock().await;
        if state.runtime.is_none() {
            state.runtime = Some(Arc::new(
                crate::native_mcp::NativeMcpRuntime::start(
                    self.actor_session_id,
                    state.configured_servers.clone(),
                )
                .await?,
            ));
        }
        Ok(state
            .runtime
            .as_ref()
            .expect("runtime was initialized")
            .clone())
    }

    pub(crate) async fn runtime_mcp_tools(&self) -> Result<Value> {
        Ok(serde_json::to_value(
            self.native_mcp_runtime().await?.definitions(),
        )?)
    }

    pub(crate) async fn runtime_mcp_call(&self, name: &str, arguments: Value) -> Result<Value> {
        self.runtime_mcp_call_with_control(name, arguments, None)
            .await
    }

    async fn runtime_mcp_call_with_control(
        &self,
        name: &str,
        arguments: Value,
        cancellation: Option<CancellationToken>,
    ) -> Result<Value> {
        self.native_mcp_runtime()
            .await?
            .call(name, arguments, cancellation.as_ref())
            .await
            .map(crate::native_harness::lift_mcp_image_blocks)
    }

    pub(crate) fn configure_native_skill_roots(&self, roots: Vec<PathBuf>) {
        *self
            .native_skill_roots
            .write()
            .unwrap_or_else(|p| p.into_inner()) = roots;
        *self
            .native_context
            .write()
            .unwrap_or_else(|p| p.into_inner()) = None;
    }

    pub(crate) fn configure_native_context(
        &self,
        context: Arc<crate::native_context::NativeContext>,
    ) {
        *self
            .native_context
            .write()
            .unwrap_or_else(|p| p.into_inner()) = Some(context);
    }

    async fn native_context(&self) -> Result<Arc<crate::native_context::NativeContext>> {
        let cached = self
            .native_context
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(context) = cached {
            return Ok(context);
        }
        let roots = self
            .native_skill_roots
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let context = Arc::new(
            crate::native_context::NativeContext::load(self.runtime_root.clone(), roots).await?,
        );
        self.configure_native_context(context.clone());
        Ok(context)
    }

    /// One discoverable surface for command SDKs and code-mode workers. The
    /// provider-facing MCP surface remains deliberately curated separately.
    pub(crate) async fn catalog_specs(&self) -> Result<Vec<Value>> {
        let mut by_name = BTreeMap::new();
        let mut specs = crate::native_harness::builtin_tool_specs();
        specs.extend(self.mcp_specs(true));
        specs.push(runtime_exec_spec());
        let context = self.native_context().await?;
        if context.has_skills() {
            specs.push(context.skill_tool_spec());
        }
        for definition in self.native_mcp_runtime().await?.definitions() {
            specs.push(json!({
                "name": definition.name,
                "description": definition.description,
                "inputSchema": definition.input_schema,
            }));
        }
        add_action_metadata(&mut specs);
        for spec in specs {
            if let Some(name) = spec.get("name").and_then(Value::as_str) {
                by_name.insert(name.to_string(), spec);
            }
        }
        Ok(by_name.into_values().collect())
    }

    pub fn specs(&self) -> Vec<Value> {
        self.specs_for_role(self.is_director())
    }

    fn specs_for_role(&self, director: bool) -> Vec<Value> {
        let mut specs = agent_tool_specs_with_capabilities_and_consultation(
            self.provider,
            self.subagents_enabled,
            self.shared_work.is_some(),
            self.team_policy.as_ref(),
            director,
            director || self.desktop_granted,
            self.watcher_yield_enabled,
        );
        if self.web_search.is_some() {
            specs.push(web_search_tool_spec());
        }
        if self.autonomy.is_some() {
            specs.extend(autonomy_tool_specs());
        }
        specs.push(harness_tool_spec());
        let extension_api = self.extension_api_snapshot();
        specs.extend(extension_api.tool_specs());
        specs.extend(extension_api.command_specs());
        add_action_metadata(&mut specs);
        specs
    }

    pub(crate) fn configure_extension_workflows(
        &self,
        workflows: Vec<crate::BluWorkflowDefinition>,
    ) {
        *self
            .extension_workflows
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = workflows;
    }

    pub(crate) fn configure_extension_api(
        &self,
        snapshot: crate::ExtensionApiSnapshot,
    ) -> Result<()> {
        snapshot.validate()?;
        *self
            .extension_api
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = snapshot;
        Ok(())
    }

    fn extension_api_snapshot(&self) -> crate::ExtensionApiSnapshot {
        self.extension_api
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn extension_tool_names(&self) -> Vec<String> {
        let snapshot = self.extension_api_snapshot();
        snapshot
            .tool_wires()
            .into_iter()
            .chain(snapshot.command_wires())
            .map(|wire| format!("mcp__borg_agent__{wire}"))
            .collect()
    }

    /// The durable journal, as a trait object.
    ///
    /// Derived from the autonomy tier because both live on the same pool, and
    /// the dispatcher is handed the autonomy store rather than the journal.
    /// That coupling is incidental and due to be removed; returning `dyn
    /// SessionStore` here is what stops it spreading a concrete backend into
    /// every caller in the meantime.
    pub(crate) fn session_store(&self) -> Option<Arc<dyn crate::SessionStore>> {
        self.journal.clone()
    }

    pub(crate) async fn parent_session_id(&self) -> Option<Uuid> {
        let parent = self
            .subagents
            .as_ref()?
            .get(self.actor_session_id)
            .await?
            .parent_session_id;
        (parent != self.actor_session_id).then_some(parent)
    }

    /// Whether this session is currently parked on a watcher yield.
    ///
    /// Read by the native harness at a tool-round boundary to decide that the
    /// turn is over. It deliberately reports shared state rather than naming a
    /// tool: a yield is just as often established by `exec` running
    /// `borg call await_watchers`, which re-enters the session over the agent
    /// MCP transport and never appears as a local tool call.
    pub(crate) fn watcher_yield_active(&self) -> bool {
        self.watches
            .as_ref()
            .is_some_and(|watches| watches.yielded().is_some())
    }

    /// Discard a wait that real input has already superseded.
    ///
    /// The session's standing contract is that any real input ends a wait, but
    /// a steer is delivered inside a running turn and so never reaches the
    /// boundary where the session applies that rule. The harness applies it on
    /// the session's behalf. Nothing durable is orphaned: `goal_yielded` is
    /// only journalled once the session parks at an idle boundary, which a
    /// running turn has not reached.
    pub(crate) fn clear_watcher_yield(&self) {
        if let Some(watches) = self.watches.as_ref() {
            watches.resume();
        }
    }

    pub(crate) async fn subagent_count_prompt(&self) -> String {
        let role = self
            .subagents
            .as_ref()
            .filter(|team| team.director().epoch > 0)
            .map(|team| format!("\n\n{}", team.role_prompt(self.actor_session_id)))
            .unwrap_or_default();
        let mut direct = SubagentCounts::default();
        let mut descendants = SubagentCounts::default();
        if let Some(subagents) = &self.subagents {
            let table = subagents.table.lock().await;
            if let Ok(path) = table.task_name(self.actor_session_id) {
                let prefix = format!("{path}/");
                for entry in table.entries.values() {
                    let agent = &entry.snapshot;
                    if agent.session_id != self.actor_session_id
                        && (subagents.is_director(self.actor_session_id)
                            || agent.task_name.starts_with(&prefix))
                    {
                        let status = if entry.dormant {
                            SubagentStatus::Stopped
                        } else {
                            agent.status
                        };
                        descendants.add_snapshot(agent, status);
                        if agent.parent_session_id == self.actor_session_id {
                            direct.add_snapshot(agent, status);
                        }
                    }
                }
            }
        }
        let cache_prompt = if descendants.inactive == 0 {
            ""
        } else {
            "\n\nBefore waking an inactive worker, check its usage.prompt_cache in list_agents and weigh its retained context against reprocessing its prior prompt; if it may be cold and that context is unnecessary, prefer spawn_agent with a concise brief. Unknown is not cold. Do not interrupt active work or change model/provider/billing just to chase cache savings."
        };
        let goal = match self.goals.call(SessionGoalToolRequest::Get).await {
            Ok(response) => match response.goal {
                Some(goal) => format!(
                    "Live goal state: {} ({}). This refreshed state supersedes earlier goal appendices. \
                     Paused or blocked goals require explicit human resume authorization; \
                     an unfinished objective is not permission to resume.",
                    crate::session::goal_status_name(goal.status),
                    goal.id,
                ),
                None => "Live goal state: none. This supersedes earlier goal appendices.".into(),
            },
            Err(_) => "Live goal state unavailable. Earlier goal appendices may be stale; \
                       check get_goal before relying on their status."
                .into(),
        };
        format!(
            "Live subagent counts — direct children: running={}, starting={}, waiting={}, \
             inactive={}; all descendants: running={}, starting={}, waiting={}, inactive={}. \
             Refreshed before this model request; excludes yourself. Waiting agents are idle \
             but parked on live watchers (still running work, they wake themselves) and count \
             as active. Inactive includes ready-with-nothing-pending, approval-waiting, \
             stopped, failed and dormant agents.{role}{cache_prompt}\n\n{goal}",
            direct.running,
            direct.starting,
            direct.waiting,
            direct.inactive,
            descendants.running,
            descendants.starting,
            descendants.waiting,
            descendants.inactive,
        )
    }

    pub(crate) async fn harness_prompt_appendix(&self) -> Result<String> {
        let store = self.session_store();
        let mut appendix = crate::harness::prompt_appendix(
            self.actor_session_id,
            &self.runtime_root,
            store.as_deref(),
            &self.harness_lock,
        )
        .await?;
        appendix.push_str(&crate::imported_memory::prompt_appendix(&self.runtime_root).await?);
        appendix.push_str(&self.reached_guidance_appendix());
        appendix.push_str(&self.goal_appendix().await);
        Ok(appendix)
    }

    /// The unfinished session goal, carried with the turn context so it is
    /// in front of the model on every turn, not only goal continuations, and
    /// restated with that context after a mid-turn compaction.
    async fn goal_appendix(&self) -> String {
        let Ok(response) = self.goals.call(SessionGoalToolRequest::Get).await else {
            return String::new();
        };
        match response.goal {
            Some(goal) if goal.status != crate::GoalStatus::Complete => format!(
                "\n\n## Session goal ({})\n{}",
                crate::session::goal_status_name(goal.status),
                crate::session::goal_objective_block(&goal)
            ),
            _ => String::new(),
        }
    }

    /// The current plan, restated after a mid-turn context compaction so it
    /// does not depend on the summary having kept it. The goal needs no
    /// restatement here: it rides the harness context slot.
    pub(crate) async fn compaction_plan_state(&self) -> String {
        let Ok(response) = self.todos.call(SessionTodoToolRequest::Get).await else {
            return String::new();
        };
        if response.items.is_empty() {
            return String::new();
        }
        let mut text = format!(
            "Context was compacted mid-turn; current plan (revision {}) restated by the harness:",
            response.revision
        );
        for item in &response.items {
            text.push_str(&format!(
                "\n- [{:?}] {} ({})",
                item.status, item.content, item.id
            ));
        }
        text
    }

    /// Nested AGENTS.md/CLAUDE.md files the session has already reached,
    /// re-read and restated on every request. They first arrive attached to a
    /// tool result, which is history: compaction could summarize them away,
    /// and `announced_guidance` would then never offer them again. Carrying
    /// them in the instructions keeps them in context like the root chain.
    fn reached_guidance_appendix(&self) -> String {
        const MAX_REACHED_GUIDANCE_BYTES: usize = 256 * 1024;
        let mut directories = self
            .announced_guidance
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        directories.sort();
        let mut blocks = String::new();
        for directory in directories {
            for (path, content) in
                crate::native_context::guidance_files(&directory).unwrap_or_default()
            {
                let block = crate::native_context::guidance_block(&path, &content);
                if blocks.len().saturating_add(block.len()) > MAX_REACHED_GUIDANCE_BYTES {
                    blocks.push_str(&format!(
                        "\n\nProject guidance at {} was omitted: nested guidance exceeds {} KiB. Read it directly when working there.",
                        path.display(),
                        MAX_REACHED_GUIDANCE_BYTES / 1024
                    ));
                    continue;
                }
                blocks.push_str(&block);
            }
        }
        blocks
    }

    fn is_director(&self) -> bool {
        self.subagents
            .as_ref()
            .is_none_or(|team| team.is_director(self.actor_session_id))
    }

    fn consultation_enabled(&self) -> bool {
        self.is_director()
    }

    pub async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        self.call_with_workflow_control(name, arguments, false, None)
            .await
    }

    async fn read_workspace_tool(
        &self,
        execution_provider: &dyn crate::ExecutionProvider,
        name: &str,
        mut arguments: Value,
    ) -> Result<Value> {
        if let Some(arguments) = arguments.as_object_mut() {
            arguments.remove("action");
        }
        match name {
            "read_file" => {
                let args: RuntimeReadFileArgs = serde_json::from_value(arguments)?;
                execution_provider
                    .read_file(crate::ExecutionReadRequest {
                        root: self.runtime_root.clone(),
                        path: PathBuf::from(args.path),
                        offset_line: args.offset_line.unwrap_or(1),
                        limit_lines: args.limit_lines.unwrap_or(2_000),
                        max_bytes: args
                            .max_bytes
                            .unwrap_or(RUNTIME_DEFAULT_FILE_BYTES)
                            .min(
                                self.resource_limits
                                    .as_ref()
                                    .map(|limits| limits.max_file_transfer_bytes)
                                    .unwrap_or(RUNTIME_MAX_FILE_BYTES),
                            )
                            .clamp(1, RUNTIME_MAX_FILE_BYTES)
                            as usize,
                    })
                    .await
            }
            "search_files" => {
                let args: RuntimeSearchFilesArgs = serde_json::from_value(arguments)?;
                execution_provider
                    .search_files(crate::ExecutionSearchRequest {
                        root: self.runtime_root.clone(),
                        path: PathBuf::from(args.path.unwrap_or_else(|| ".".to_string())),
                        pattern: args.pattern,
                        literal: args.literal.unwrap_or(false),
                        case_sensitive: args.case_sensitive.unwrap_or(true),
                        offset: args.offset.unwrap_or(0),
                        limit: args.limit.unwrap_or(200),
                    })
                    .await
            }
            "list_files" => {
                let args: RuntimeListFilesArgs = serde_json::from_value(arguments)?;
                self.workspace_filesystem(
                    execution_provider,
                    WorkspaceFilesystemOperation::List {
                        path: PathBuf::from(args.path.unwrap_or_else(|| ".".to_string())),
                        limit: args.limit.unwrap_or(200).clamp(1, 2_000),
                    },
                )
                .await
            }
            _ => bail!("unknown workspace read tool {name}"),
        }
    }

    async fn workspace_filesystem(
        &self,
        execution_provider: &dyn crate::ExecutionProvider,
        operation: WorkspaceFilesystemOperation,
    ) -> Result<Value> {
        let response = execution_provider
            .filesystem(
                std::slice::from_ref(&self.runtime_root),
                WorkspaceFilesystemRequest {
                    request_id: Uuid::new_v4(),
                    workspace_id: self.actor_session_id,
                    root_path: self.runtime_root.clone(),
                    timeout_ms: 30_000,
                    operation,
                },
                &self.resource_limits.clone().unwrap_or_default(),
            )
            .await;
        match response.outcome {
            WorkspaceFilesystemOutcome::Success { output } => Ok(serde_json::to_value(output)?),
            WorkspaceFilesystemOutcome::Failure {
                code,
                message,
                retryable,
            } => {
                bail!("{code:?}: {message} (retryable={retryable})")
            }
        }
    }

    // Only authorized native/runtime callers may enter here; this is not an MCP dispatch route.
    pub(crate) async fn mutate_workspace_tool(
        &self,
        execution_provider: &dyn crate::ExecutionProvider,
        name: &str,
        mut arguments: Value,
    ) -> Result<Value> {
        if let Some(arguments) = arguments.as_object_mut() {
            arguments.remove("action");
        }
        let mut overwrite_diff_context: Option<(String, String, String)> = None;
        let operation = match name {
            "write_file" => {
                let args: RuntimeWriteFileArgs = serde_json::from_value(arguments)?;
                let overwrite = args.overwrite.unwrap_or(false);
                if overwrite {
                    // Best-effort read of the prior text so overwrite results
                    // can carry a compact unified diff for the UI.
                    if let Ok(prior) = self
                        .workspace_filesystem(
                            execution_provider,
                            WorkspaceFilesystemOperation::ReadText {
                                path: PathBuf::from(&args.path),
                                max_bytes: 256 * 1024,
                            },
                        )
                        .await
                        && let Some(previous) = prior.get("text").and_then(Value::as_str)
                    {
                        overwrite_diff_context = Some((
                            args.path.clone(),
                            previous.to_string(),
                            args.content.clone(),
                        ));
                    }
                }
                WorkspaceFilesystemOperation::WriteText {
                    path: PathBuf::from(args.path),
                    text: args.content,
                    overwrite,
                    create_parent_dirs: args.create_parent_dirs.unwrap_or(true),
                }
            }
            "edit_file" => {
                let args: RuntimeEditFileArgs = serde_json::from_value(arguments)?;
                ensure!(
                    !args.old_text.is_empty(),
                    "edit_file old_text must not be empty"
                );
                let read = self
                    .workspace_filesystem(
                        execution_provider,
                        WorkspaceFilesystemOperation::ReadText {
                            path: PathBuf::from(&args.path),
                            max_bytes: RUNTIME_MAX_FILE_BYTES,
                        },
                    )
                    .await?;
                let current = read
                    .get("text")
                    .and_then(Value::as_str)
                    .context("workspace read did not return text")?;
                let matches = current.matches(&args.old_text).count();
                ensure!(
                    matches > 0,
                    "edit_file old_text was not found in {}",
                    args.path
                );
                ensure!(
                    matches == 1 || args.replace_all.unwrap_or(false),
                    "edit_file old_text matched {matches} locations in {}; set replace_all=true or provide more context",
                    args.path
                );
                let text = if args.replace_all.unwrap_or(false) {
                    current.replace(&args.old_text, &args.new_text)
                } else {
                    current.replacen(&args.old_text, &args.new_text, 1)
                };
                WorkspaceFilesystemOperation::WriteText {
                    path: PathBuf::from(args.path),
                    text,
                    overwrite: true,
                    create_parent_dirs: false,
                }
            }
            _ => bail!("unknown workspace mutation tool {name}"),
        };
        let mut result = self
            .workspace_filesystem(execution_provider, operation)
            .await?;
        if let Some((path, previous, updated)) = overwrite_diff_context
            && previous != updated
            && let Some(diff) = build_compact_unified_diff(&path, &previous, &updated, 16 * 1024)
            && let Some(object) = result.as_object_mut()
        {
            object.insert(
                "changes".to_string(),
                json!([{
                    "path": path,
                    "kind": { "type": "update" },
                    "diff": diff,
                }]),
            );
        }
        Ok(result)
    }

    pub(crate) async fn call_without_extension_hooks(
        &self,
        name: &str,
        arguments: Value,
        workflow_approved: bool,
        workflow_cancel: Option<CancellationToken>,
    ) -> Result<Value> {
        self.call_with_workflow_control_unhooked(
            name,
            arguments,
            workflow_approved,
            workflow_cancel,
            None,
        )
        .await
    }

    pub(crate) async fn call_extension_command(
        &self,
        name: &str,
        arguments: Value,
        invocation_id: Uuid,
        workflow_approved: bool,
        workflow_cancel: Option<CancellationToken>,
    ) -> Result<Value> {
        anyhow::ensure!(
            self.extension_api_snapshot().command(name).is_some(),
            "unknown extension command {name}"
        );
        self.call_with_workflow_control_and_invocation(
            name,
            arguments,
            workflow_approved,
            workflow_cancel,
            Some(invocation_id),
        )
        .await
    }

    /// Run one capability. A call with the wrong name or arguments fails with
    /// the shape the capability expects, so the caller's next try can be right.
    pub(crate) fn call_with_workflow_control<'a>(
        &'a self,
        name: &'a str,
        arguments: Value,
        workflow_approved: bool,
        workflow_cancel: Option<CancellationToken>,
    ) -> futures::future::BoxFuture<'a, Result<Value>> {
        self.call_action(
            &Uuid::new_v4().to_string(),
            name,
            arguments,
            workflow_approved,
            workflow_cancel,
        )
    }

    pub(crate) fn call_action<'a>(
        &'a self,
        tool_call_id: &str,
        name: &'a str,
        mut arguments: Value,
        workflow_approved: bool,
        workflow_cancel: Option<CancellationToken>,
    ) -> futures::future::BoxFuture<'a, Result<Value>> {
        let tool_call_id = tool_call_id.to_owned();
        Box::pin(async move {
            let asynchronous = arguments
                .as_object_mut()
                .and_then(|args| args.remove("async"));
            let immediate = policy_flag(asynchronous, "async")?;
            let blocking = policy_flag(
                arguments
                    .as_object_mut()
                    .and_then(|args| args.remove("blocking")),
                "blocking",
            )?;
            ensure!(
                !(immediate && blocking),
                "async and blocking cannot both be true"
            );
            // Decided before the action moves its arguments into the call.
            let grace = if immediate {
                Some(Duration::ZERO)
            } else if blocking || unbounded_wait(name, &arguments) {
                None
            } else {
                Some(Duration::from_secs(10))
            };
            if let Some(watches) = &self.watches {
                let shell_start =
                    matches!(name, "exec" | "exec_command") && arguments.get("cmd").is_some();
                // A backgrounded shell's watch id is its exec session id.
                let polled_shell = matches!(name, "exec" | "exec_command" | "write_stdin")
                    .then(|| arguments.get("session_id").and_then(Value::as_str))
                    .flatten()
                    .and_then(|id| Uuid::parse_str(id).ok());
                let polled_watches = watches.clone();
                let dispatcher = self.clone();
                let tool = name.to_owned();
                let label = arguments
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or(name)
                    .to_owned();
                let cancel = workflow_cancel.unwrap_or_default().child_token();
                let execution_cancel = cancel.clone();
                let mut result = watches
                    .run_action(
                        &tool_call_id,
                        &label,
                        name,
                        async move {
                            // A detached shell's identity is public before
                            // startup can finish. Queue stdin until it settles.
                            let _startup = shell_start.then(|| {
                                let id = crate::watch::action_job_id().unwrap();
                                dispatcher
                                    .shell_startups
                                    .write()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                    .insert(id, CancellationToken::new());
                                PendingShellStartup {
                                    id,
                                    startups: dispatcher.shell_startups.clone(),
                                }
                            });
                            let result = dispatcher
                                .call_with_workflow_control_direct(
                                    &tool,
                                    arguments,
                                    workflow_approved,
                                    Some(execution_cancel),
                                )
                                .await;
                            // A poll that saw the shell end carries its result,
                            // so the shell's own completion notice is redundant.
                            if let Some(shell) = polled_shell
                                && result.as_ref().is_ok_and(|value| value["running"] == false)
                            {
                                polled_watches.collected(shell).await;
                            }
                            result
                        },
                        cancel,
                        grace,
                    )
                    .await?;
                if shell_start && result["background"] == true {
                    result["session_id"] = result["watch_id"].clone();
                }
                return Ok(result);
            }
            crate::watch::with_action_tool_call_id(
                tool_call_id,
                self.call_with_workflow_control_direct(
                    name,
                    arguments,
                    workflow_approved,
                    workflow_cancel,
                ),
            )
            .await
        })
    }

    async fn call_with_workflow_control_direct(
        &self,
        name: &str,
        arguments: Value,
        workflow_approved: bool,
        workflow_cancel: Option<CancellationToken>,
    ) -> Result<Value> {
        let sent = arguments.clone();
        let mut error = match self
            .dispatch(name, arguments, workflow_approved, workflow_cancel.clone())
            .await
        {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let mut specs = self.mcp_specs(true);
        specs.push(runtime_exec_spec());
        let spec = specs
            .iter()
            .find(|spec| spec.get("name").and_then(Value::as_str) == Some(name));
        let malformed = error.chain().any(|cause| cause.is::<serde_json::Error>());
        // A direct call to a capability the model has no declared tool for
        // arrives with its numbers and booleans stringified, as through the
        // `capability` passthrough. Arguments that failed to deserialize ran
        // nothing, so retry once with the declared types put back.
        if let (Some(spec), true) = (spec, malformed) {
            let restored = restore_declared_types(
                sent.clone(),
                spec.get("inputSchema").or_else(|| spec.get("input_schema")),
            );
            if restored != sent {
                match self
                    .dispatch(name, restored, workflow_approved, workflow_cancel)
                    .await
                {
                    Ok(value) => return Ok(value),
                    Err(retry) => error = retry,
                }
            }
        }
        if spec.is_some() && !error.chain().any(|cause| cause.is::<serde_json::Error>()) {
            return Err(error);
        }
        Err(anyhow::anyhow!(
            crate::capability_catalog::corrective_error(&specs, name, &format!("{error:#}"),)
        ))
    }

    /// What a `capability` call resolves to. See [`classify_capability_call`].
    fn classify_capability_call<'a>(
        &self,
        arguments: &'a Value,
        specs: &[Value],
    ) -> CapabilityInvocation<'a> {
        classify_capability_call(arguments, specs)
    }

    /// Invoke a capability the model has no dedicated tool for, or search the
    /// catalog when it does not know what exists.
    async fn call_capability_by_name(
        &self,
        arguments: Value,
        workflow_cancel: Option<CancellationToken>,
    ) -> Result<Value> {
        let specs = self.catalog_specs().await?;
        match self.classify_capability_call(&arguments, &specs) {
            CapabilityInvocation::Search { query, limit } => Ok(Value::Array(
                crate::capability_catalog::search(&specs, query, limit),
            )),
            CapabilityInvocation::MissingName => {
                bail!("`capability` needs either a `name` to invoke or a `search` to discover one")
            }
            CapabilityInvocation::HasItsOwnTool(name) => bail!(
                "`{name}` has its own tool - call it directly. Its schema carries the rules that \
                 make the call correct and this path would drop them."
            ),
            CapabilityInvocation::Unknown { name } => Err(anyhow::anyhow!(
                crate::capability_catalog::corrective_error(
                    &specs,
                    name,
                    "no such capability on this host",
                )
            )),
            CapabilityInvocation::Forward { name, arguments } => {
                let mut arguments = arguments;
                if let Some(args) = arguments.as_object_mut() {
                    args.remove("async");
                    args.remove("blocking");
                }
                self.call_with_workflow_control_direct(name, arguments, true, workflow_cancel)
                    .await
            }
        }
    }

    async fn dispatch(
        &self,
        name: &str,
        arguments: Value,
        workflow_approved: bool,
        workflow_cancel: Option<CancellationToken>,
    ) -> Result<Value> {
        if matches!(
            name,
            "consult_model"
                | "consult_peer"
                | "rotate_peer"
                | "update_agent_settings"
                | "request_secret"
        ) && let Some(team) = &self.subagents
        {
            team.require_director(self.actor_session_id)?;
        }
        let mut workflow_approved = workflow_approved;
        let trusted_settings = crate::self_service::trusted_settings_sections(name, &arguments);
        let workspace_effect = workspace_effect(name, &arguments);
        if (matches!(
            name,
            "runtime_exec" | "run_blu_workflow" | "computer_use" | "lane_job" | "lane_service"
        ) || (name == "context" && arguments.get("op").and_then(Value::as_str) == Some("edit"))
            || workspace_effect.is_some()
            || !trusted_settings.is_empty())
            && !workflow_approved
            && self.runtime_permission != crate::PermissionMode::FullAccess
        {
            let approvals = self
                .tool_approvals
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            // Trust-bearing settings writes are a privilege escalation; when
            // no human approval channel exists they must not proceed at all.
            ensure!(
                approvals.is_some() || trusted_settings.is_empty(),
                "update_agent_settings cannot change [{}] without an explicit approval; ask the user to edit the agent config or switch to Full Access",
                trusted_settings.join(", ")
            );
            if let Some(approvals) = approvals {
                let (title, detail) = match workspace_effect {
                    Some((title, detail)) => (title.to_string(), detail),
                    None if trusted_settings.is_empty() => (
                        format!("Use Borg {name}"),
                        serde_json::to_string(&arguments)?,
                    ),
                    None => (
                        format!("Change trusted settings [{}]", trusted_settings.join(", ")),
                        serde_json::to_string(&arguments)?,
                    ),
                };
                ensure!(
                    detail.len() <= crate::MAX_HOOK_ARGUMENT_BYTES,
                    "tool request is too large to display for approval; split it into smaller calls"
                );
                let request = approvals.request(title, detail);
                let decision = if let Some(cancel) = &workflow_cancel {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => bail!("tool approval was cancelled"),
                        decision = request => decision?,
                    }
                } else {
                    request.await?
                };
                ensure!(
                    decision != crate::ApprovalDecision::Deny,
                    "tool execution was denied by the approval policy"
                );
                workflow_approved = true;
            }
        }
        self.call_with_workflow_control_and_invocation(
            name,
            arguments,
            workflow_approved,
            workflow_cancel,
            None,
        )
        .await
    }

    async fn call_with_workflow_control_and_invocation(
        &self,
        name: &str,
        mut arguments: Value,
        workflow_approved: bool,
        workflow_cancel: Option<CancellationToken>,
        explicit_invocation_id: Option<Uuid>,
    ) -> Result<Value> {
        if let Some(arguments) = arguments.as_object_mut() {
            arguments.remove("action");
        }
        let is_command = self.extension_api_snapshot().command(name).is_some();
        let event_prefix = if is_command { "command" } else { "tool" };
        let serialized = serde_json::to_vec(&arguments)?;
        let invocation_id = explicit_invocation_id.unwrap_or_else(|| {
            Uuid::new_v5(
                &self.actor_session_id,
                &[
                    event_prefix.as_bytes(),
                    b"\0",
                    name.as_bytes(),
                    b"\0",
                    &serialized,
                ]
                .concat(),
            )
        });
        let hook_arguments = crate::bounded_hook_arguments(&arguments);
        let before_event = format!("{event_prefix}_execute_before");
        self.run_extension_hooks(
            &before_event,
            invocation_id,
            json!({
                "event": before_event.as_str(),
                "session_id": self.actor_session_id,
                "call_id": invocation_id,
                "tool": (!is_command).then_some(name),
                "command": is_command.then_some(name),
                "arguments": hook_arguments.clone(),
            }),
        )
        .await?;
        let result = self
            .call_with_workflow_control_unhooked(
                name,
                arguments,
                workflow_approved,
                workflow_cancel,
                explicit_invocation_id,
            )
            .await;
        let after_event = format!("{event_prefix}_execute_after");
        let after_arguments = match &result {
            Ok(output) => json!({
                "event": after_event.as_str(),
                "session_id": self.actor_session_id,
                "call_id": invocation_id,
                "tool": (!is_command).then_some(name),
                "command": is_command.then_some(name),
                "arguments": hook_arguments,
                "result": crate::bounded_hook_arguments(output),
            }),
            Err(error) => json!({
                "event": after_event.as_str(),
                "session_id": self.actor_session_id,
                "call_id": invocation_id,
                "tool": (!is_command).then_some(name),
                "command": is_command.then_some(name),
                "arguments": hook_arguments,
                "error": error.to_string(),
            }),
        };
        if let Err(error) = self
            .run_extension_hooks(&after_event, invocation_id, after_arguments)
            .await
        {
            tracing::warn!(%error, event = %after_event, name, "extension lifecycle hook failed");
        }
        result
    }

    pub(crate) async fn run_extension_hooks(
        &self,
        event: &str,
        invocation_id: Uuid,
        arguments: Value,
    ) -> Result<()> {
        let snapshot = self.extension_api_snapshot();
        let Some(context) = self.blu_workflows.as_ref() else {
            anyhow::ensure!(
                !snapshot.hooks.iter().any(|hook| hook.event == event),
                "extension hooks are unavailable for this session"
            );
            return Ok(());
        };
        let arguments = crate::bounded_hook_arguments(&arguments);
        for hook in snapshot.hooks.iter().filter(|hook| hook.event == event) {
            let workflow = (context.snapshot)()
                .into_iter()
                .find(|workflow| {
                    workflow.extension_id == hook.extension_id && workflow.name == hook.workflow
                })
                .with_context(|| {
                    format!(
                        "extension hook {}:{} references missing workflow {}:{}",
                        hook.extension_id, hook.name, hook.extension_id, hook.workflow
                    )
                })?;
            let workflow_id = Uuid::new_v5(
                &invocation_id,
                format!("extension-hook:{event}:{}:{}", hook.extension_id, hook.name).as_bytes(),
            );
            self.run_workflow_definition_with_arguments(
                context,
                workflow,
                workflow_id,
                arguments.clone(),
                false,
                None,
            )
            .await?;
        }
        Ok(())
    }

    async fn call_with_workflow_control_unhooked(
        &self,
        name: &str,
        arguments: Value,
        workflow_approved: bool,
        workflow_cancel: Option<CancellationToken>,
        explicit_invocation_id: Option<Uuid>,
    ) -> Result<Value> {
        if matches!(
            name,
            "consult_model"
                | "consult_peer"
                | "rotate_peer"
                | "update_agent_settings"
                | "request_secret"
        ) && let Some(team) = &self.subagents
        {
            team.require_director(self.actor_session_id)?;
        }
        if let Some(tool) = self.extension_api_snapshot().tool(name).cloned() {
            let context = self
                .blu_workflows
                .as_ref()
                .context("extension workflow tools are unavailable for this session")?;
            let workflow = (context.snapshot)()
                .into_iter()
                .find(|workflow| {
                    workflow.extension_id == tool.extension_id && workflow.name == tool.workflow
                })
                .with_context(|| {
                    format!(
                        "extension tool {} references missing workflow {}:{}",
                        tool.wire_name, tool.extension_id, tool.workflow
                    )
                })?;
            let serialized = serde_json::to_vec(&arguments)?;
            let workflow_id = Uuid::new_v5(
                &self.actor_session_id,
                &[tool.wire_name.as_bytes(), b"\0", &serialized].concat(),
            );
            return self
                .run_workflow_definition_with_arguments(
                    context,
                    workflow,
                    workflow_id,
                    arguments,
                    workflow_approved,
                    workflow_cancel,
                )
                .await;
        }
        if let Some(command) = self.extension_api_snapshot().command(name).cloned() {
            let context = self
                .blu_workflows
                .as_ref()
                .context("extension command workflows are unavailable for this session")?;
            let workflow = (context.snapshot)()
                .into_iter()
                .find(|workflow| {
                    workflow.extension_id == command.extension_id
                        && workflow.name == command.workflow
                })
                .with_context(|| {
                    format!(
                        "extension command {} references missing workflow {}:{}",
                        command.name, command.extension_id, command.workflow
                    )
                })?;
            let serialized = serde_json::to_vec(&arguments)?;
            let workflow_id = explicit_invocation_id.unwrap_or_else(|| {
                Uuid::new_v5(
                    &self.actor_session_id,
                    &[name.as_bytes(), b"\0", &serialized].concat(),
                )
            });
            return self
                .run_workflow_definition_with_arguments(
                    context,
                    workflow,
                    workflow_id,
                    arguments,
                    workflow_approved,
                    workflow_cancel,
                )
                .await;
        }
        match name {
            "request_secret" => {
                let args: crate::sensitive_input::RequestSecretArgs =
                    serde_json::from_value(arguments)?;
                if crate::sensitive_input::builtin_credential(&args.provider).is_none() {
                    let settings = self.self_service.call("get_agent_settings", json!({}))?;
                    ensure!(
                        settings
                            .get("settings")
                            .and_then(|settings| settings.get("providers"))
                            .and_then(|providers| providers.get(&args.provider))
                            .is_some(),
                        "Configure the custom provider in Settings before requesting its key"
                    );
                }
                let requests = self
                    .secret_requests
                    .read()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone()
                    .context("Secret requests require a live interactive session")?;
                requests.request(args).await
            }
            "read_file" | "search_files" | "list_files" => {
                self.read_workspace_tool(self.execution_provider().as_ref(), name, arguments)
                    .await
            }
            "exec" | "exec_command" | "write_stdin" | "write_file" | "edit_file" => {
                ensure!(
                    workflow_approved
                        || self.runtime_permission == crate::PermissionMode::FullAccess
                        || workspace_effect(name, &arguments).is_none(),
                    "{name} requires Full Access or an explicit approval"
                );
                if matches!(name, "write_file" | "edit_file") {
                    self.mutate_workspace_tool(self.execution_provider().as_ref(), name, arguments)
                        .await
                } else {
                    self.shell_tool(name, arguments, workflow_cancel).await
                }
            }
            "watch" => {
                ensure!(
                    self.runtime_permission == crate::PermissionMode::FullAccess
                        || workflow_approved,
                    "watch requires Full Access or an explicit approval"
                );
                let args: crate::watch::WatchArgs = serde_json::from_value(arguments)?;
                let watches = self
                    .watches
                    .as_ref()
                    .context("watchers are unavailable for this session")?;
                if !args.agents.is_empty() {
                    let team = self.subagents.as_ref().context(
                        "agent watches require your own children; use followup_task and get_message_status for peer replies",
                    )?;
                    let mut subjects = Vec::with_capacity(args.agents.len());
                    for subject in &args.agents {
                        let agent = team.get(*subject).await;
                        ensure!(
                            agent.as_ref().is_some_and(
                                |agent| agent.parent_session_id == self.actor_session_id
                            ),
                            "watch cannot observe {subject}: it is not your child; use followup_task and get_message_status for peer replies"
                        );
                        subjects.push(agent.expect("authorized child"));
                    }
                    for agent in subjects {
                        watches
                            .observe_agent(
                                agent.session_id,
                                crate::session::subject_life(agent.lifecycle()),
                                &agent.task_name,
                            )
                            .await;
                    }
                }
                let timeout = self
                    .resource_limits
                    .as_ref()
                    .map(|limits| limits.max_workspace_command_timeout_ms)
                    .unwrap_or(24 * 60 * 60 * 1000);
                Ok(serde_json::to_value(
                    watches
                        .start(
                            self.actor_session_id,
                            &self.runtime_root,
                            args,
                            self.session_store(),
                            timeout,
                            &self.environment_for_command(),
                        )
                        .await?,
                )?)
            }
            "await_watchers" | "await_watches" => {
                ensure!(
                    self.watcher_yield_enabled,
                    "watcher yield is disabled; set capabilities.watcher_yield = true to opt in"
                );
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    watch_ids: Vec<Uuid>,
                    reason: String,
                }
                let args: Args = serde_json::from_value(arguments)?;
                ensure!(
                    !args.watch_ids.is_empty(),
                    "name the watchers the remaining work is blocked on"
                );
                ensure!(
                    !args.reason.trim().is_empty(),
                    "state why no other work is actionable"
                );
                let watches = self
                    .watches
                    .as_ref()
                    .context("watchers are unavailable for this session")?;
                // A watcher that finished or was pruned between the decision and
                // this call is not an error: report it so the model keeps working
                // instead of stranding on something that will never fire again.
                Ok(
                    match watches.begin_yield(&args.watch_ids, &args.reason).await {
                        Some(yielded) => json!({
                            "status": "waiting",
                            "watch_ids": yielded.watch_ids,
                            "reason": yielded.reason,
                            "detail": "Parked until a watcher reports. This turn ends after your next response: answer anything the human asked, and start no new work.",
                        }),
                        None => json!({
                            "status": "not_waiting",
                            "detail": "None of those watchers is still running, so there is nothing to wait for. Re-check their output and continue with the remaining work.",
                            "watchers": watches.list_for(&args.watch_ids).await,
                        }),
                    },
                )
            }
            "list_watchers" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    #[serde(default)]
                    watch_ids: Vec<Uuid>,
                }
                let args: Args = serde_json::from_value(arguments)?;
                let watches = self
                    .watches
                    .as_ref()
                    .context("watchers are unavailable for this session")?;
                // A session's finished watchers accumulate with their full
                // output; listing them all floods the context. Results come
                // only for the watchers asked for by id.
                let listed = if args.watch_ids.is_empty() {
                    let mut listed = watches.list().await;
                    for info in &mut listed {
                        info.result = None;
                    }
                    listed
                } else {
                    watches.list_for(&args.watch_ids).await
                };
                Ok(serde_json::to_value(listed)?)
            }
            "stop_watcher" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    watch_id: Uuid,
                }
                let args: Args = serde_json::from_value(arguments)?;
                Ok(serde_json::to_value(
                    self.watches
                        .as_ref()
                        .context("watchers are unavailable for this session")?
                        .stop_for_model(args.watch_id)
                        .await?,
                )?)
            }
            "list_workflows" | "list_blu_workflows" => {
                let _: NoArgs = serde_json::from_value(arguments)?;
                let context = self
                    .blu_workflows
                    .as_ref()
                    .context("workflow tools are unavailable for this session")?;
                let blu_only = name == "list_blu_workflows";
                Ok(json!({
                    "workflows": (context.snapshot)()
                        .into_iter()
                        .filter(|workflow| !blu_only || workflow.runtime == crate::WorkflowRuntime::Blu)
                        .map(|workflow| json!({
                            "extension_id": workflow.extension_id,
                            "name": workflow.name,
                            "description": workflow.description,
                            "runtime": workflow.runtime,
                        }))
                        .collect::<Vec<_>>()
                }))
            }
            "run_workflow" => {
                let args: RunWorkflowArgs = serde_json::from_value(arguments)?;
                let context = self
                    .blu_workflows
                    .as_ref()
                    .context("workflow tools are unavailable for this session")?;
                let workflow = (context.snapshot)()
                    .into_iter()
                    .find(|workflow| {
                        workflow.extension_id == args.extension_id && workflow.name == args.name
                    })
                    .with_context(|| {
                        format!(
                            "workflow {}:{} is not present in the current extension snapshot",
                            args.extension_id, args.name
                        )
                    })?;
                self.run_workflow_definition(
                    context,
                    workflow,
                    args.workflow_id,
                    workflow_approved,
                    workflow_cancel,
                )
                .await
            }
            "run_blu_extension" => {
                let args: RunBluExtensionArgs = serde_json::from_value(arguments)?;
                let context = self
                    .blu_workflows
                    .as_ref()
                    .context("Blu workflow tools are unavailable for this session")?;
                let workflow = (context.snapshot)()
                    .into_iter()
                    .find(|workflow| {
                        workflow.extension_id == args.extension_id && workflow.name == args.name
                    })
                    .with_context(|| {
                        format!(
                            "Blu workflow {}:{} is not present in the current extension snapshot",
                            args.extension_id, args.name
                        )
                    })?;
                anyhow::ensure!(
                    workflow.runtime == crate::WorkflowRuntime::Blu,
                    "run_blu_extension can only invoke Blu workflows; use run_workflow for {}",
                    workflow.runtime.label()
                );
                self.run_workflow_definition(
                    context,
                    workflow,
                    args.workflow_id,
                    workflow_approved,
                    workflow_cancel,
                )
                .await
            }
            "computer_use" => {
                ensure!(
                    self.runtime_permission == crate::PermissionMode::FullAccess
                        || workflow_approved,
                    "computer use requires Full Access or explicit approval, including observation"
                );
                if !self.is_director() && !self.desktop_granted {
                    crate::computer_use::ensure_private_display_only(&arguments)?;
                }
                let cancel = workflow_cancel.unwrap_or_default();
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => bail!("computer use was cancelled; observe before retrying an action"),
                    result = self.persistent_runtimes.computer_use(self.actor_session_id, arguments) => result,
                }
            }
            #[cfg(unix)]
            "lane_job" | "lane_service" => {
                ensure!(
                    self.runtime_permission == crate::PermissionMode::FullAccess
                        || workflow_approved,
                    "{name} requires Full Access or explicit approval"
                );
                let caller = self.lane_caller();
                if name == "lane_service" {
                    return self.lanes.service(&caller, arguments).await;
                }
                let (mut result, watch) = self.lanes.job(&caller, arguments).await?;
                if let Some(watch) = watch {
                    result["watch"] = match self.watches.as_ref() {
                        None => {
                            json!({"error": "watchers are unavailable for this session; use wait"})
                        }
                        Some(watches) => {
                            let args = crate::watch::WatchArgs {
                                command: watch.command,
                                label: watch.label,
                                notify_on: Some(crate::watch::NotifyOn::Exit),
                                ..Default::default()
                            };
                            match watches
                                .start(
                                    self.actor_session_id,
                                    &self.runtime_root,
                                    args,
                                    self.session_store(),
                                    24 * 60 * 60 * 1000,
                                    &self.environment_for_command(),
                                )
                                .await
                            {
                                Ok(info) => serde_json::to_value(info)?,
                                Err(error) => json!({"error": error.to_string()}),
                            }
                        }
                    };
                }
                Ok(result)
            }
            "context" => {
                self.context_editor
                    .call(
                        arguments,
                        workflow_approved
                            || self.runtime_permission == crate::PermissionMode::FullAccess,
                    )
                    .await
            }
            "harness" => {
                crate::harness::call(
                    arguments,
                    self.actor_session_id,
                    &self.runtime_root,
                    self.session_store().as_deref(),
                    &self.harness_lock,
                    workflow_approved
                        || self.runtime_permission == crate::PermissionMode::FullAccess,
                )
                .await
            }
            "runtime_exec" => {
                let args: PersistentRuntimeArgs = serde_json::from_value(arguments)?;
                self.run_persistent_runtime(args, workflow_approved, workflow_cancel)
                    .await
                    .map(lift_runtime_value_attachments)
            }
            "get_tool_context" => {
                let _: NoArgs = serde_json::from_value(arguments)?;
                Ok(
                    json!({"session_id": self.actor_session_id, "assigned_directory": self.runtime_root,
                    "default_tool_directory": self.runtime_root,
                    "shell_directory": self.shell_directory.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone().unwrap_or_else(|| self.runtime_root.clone()),
                    "source": "session launch and explicit shell cd tracking", "observed_at": Utc::now(),
                    "caveat": "A literal leading shell cd changes shell commands only, not the assigned root of runtime/read/search/LSP. Explicit paths override defaults within existing path policy; no automatic worktree takeover."}),
                )
            }
            "query_history" => {
                let query: crate::SessionHistoryQuery = serde_json::from_value(arguments)?;
                let store = self
                    .session_store()
                    .context("lossless session history is unavailable for this session")?;
                let page = if query.all_sessions {
                    store.search_all_sessions(query).await?
                } else {
                    store.query_history(self.actor_session_id, query).await?
                };
                Ok(serde_json::to_value(page)?)
            }
            "history_index" => {
                let args: HistoryIndexArgs = serde_json::from_value(arguments)?;
                let store = self
                    .session_store()
                    .context("lossless session history is unavailable for this session")?;
                history_index_response(store.as_ref(), self.actor_session_id, args).await
            }
            "get_goal" => {
                let _: NoArgs = serde_json::from_value(arguments)?;
                goal_response(self.goals.call(SessionGoalToolRequest::Get).await)
            }
            "create_goal" => {
                let args: CreateGoalArgs = serde_json::from_value(arguments)?;
                goal_response(
                    self.goals
                        .call(SessionGoalToolRequest::Create {
                            objective: args.objective,
                            token_budget: args.token_budget,
                        })
                        .await,
                )
            }
            "update_goal" => {
                let args: UpdateGoalArgs = serde_json::from_value(arguments)?;
                goal_response(
                    self.goals
                        .call(SessionGoalToolRequest::Update {
                            status: args.status,
                        })
                        .await,
                )
            }
            "consult_model" => {
                anyhow::ensure!(
                    self.consultation_enabled(),
                    "model consultation is disabled for peer sessions"
                );
                let args: ConsultModelArgs = serde_json::from_value(arguments)?;
                let consultation = self
                    .consultation
                    .as_ref()
                    .context("model consultation is disabled for this session")?
                    .call(args.profile, args.prompt)
                    .await
                    .map_err(|error| anyhow::anyhow!(error))?;
                Ok(json!({
                    "provider": consultation.provider.catalog_backend(),
                    "model": consultation.model,
                    "response": consultation.final_text,
                }))
            }
            "consult_peer" => {
                anyhow::ensure!(
                    self.consultation_enabled(),
                    "persistent peer consultation is disabled for peer sessions"
                );
                anyhow::ensure!(
                    self.subagents_enabled,
                    "persistent peer consultation requires subagents"
                );
                let args: ConsultPeerArgs = serde_json::from_value(arguments)?;
                self.subagents
                    .as_ref()
                    .context("persistent peer consultation is disabled for this session")?
                    .consult_peer(self.provider, args.profile.as_deref(), &args.prompt)
                    .await
            }
            "rotate_peer" => {
                anyhow::ensure!(
                    self.consultation_enabled(),
                    "persistent peer rotation is disabled for peer sessions"
                );
                anyhow::ensure!(
                    self.subagents_enabled,
                    "persistent peer rotation requires subagents"
                );
                let args: RotatePeerArgs = serde_json::from_value(arguments)?;
                self.subagents
                    .as_ref()
                    .context("persistent peer rotation is disabled for this session")?
                    .rotate_peer(
                        self.provider,
                        args.profile.as_deref(),
                        args.handoff.as_deref(),
                    )
                    .await
            }
            "show_image" => {
                let args: ShowImageArgs = serde_json::from_value(arguments)?;
                self.show_image(args).await
            }
            "get_plan" => {
                let _: NoArgs = serde_json::from_value(arguments)?;
                todo_response(self.todos.call(SessionTodoToolRequest::Get).await)
            }
            "update_plan" => {
                let args: UpdatePlanArgs = serde_json::from_value(arguments)?;
                todo_response(
                    self.todos
                        .call(SessionTodoToolRequest::Update {
                            items: args.plan,
                            expected_revision: args.expected_revision,
                        })
                        .await,
                )
            }
            #[cfg(unix)]
            "lane_workspace" => {
                let args: LaneWorkspaceArgs = serde_json::from_value(arguments)?;
                self.call_lane_workspace(args).await
            }
            "lsp_release_idle" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct ReleaseIdleArgs {
                    idle_seconds: Option<u64>,
                }
                let args: ReleaseIdleArgs = serde_json::from_value(arguments)?;
                let idle_seconds = args.idle_seconds.unwrap_or(60);
                self.lsp.release_idle(idle_seconds).await
            }
            "lsp_status" => {
                let _: NoArgs = serde_json::from_value(arguments)?;
                Ok(self.lsp.status().await)
            }
            "get_provider_capabilities" => {
                let _: NoArgs = serde_json::from_value(arguments)?;
                let providers = crate::provider_usage::refresh_provider_capability_usage(
                    &self.provider_capabilities,
                )
                .await;
                Ok(json!({
                    "providers": providers,
                    "session_capabilities": { "subagents": self.subagents_enabled },
                    "instruction": "Provider admission is host-local; it does not enable session tools. Check session_capabilities.subagents before delegation or messaging, and provider can_spawn before cross-provider work."
                }))
            }
            "select_provider_account" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct SelectProviderAccountArgs {
                    provider: String,
                    account: String,
                }
                let args: SelectProviderAccountArgs = serde_json::from_value(arguments)?;
                let provider = match args.provider.trim().to_ascii_lowercase().as_str() {
                    "claude" => CodingProvider::Claude,
                    "codex" => CodingProvider::Codex,
                    other => anyhow::bail!(
                        "only claude and codex keep subscription accounts; {other} has none"
                    ),
                };
                let auth = match provider {
                    CodingProvider::Claude => borg_provider::ProviderAuthProvider::Claude,
                    _ => borg_provider::ProviderAuthProvider::Openai,
                };
                let billed_by_api_key = match provider {
                    CodingProvider::Claude => borg_provider::credentials::claude_uses_api_key(),
                    _ => borg_provider::credentials::openai_uses_api_key(),
                };
                anyhow::ensure!(
                    !billed_by_api_key,
                    "{} turns currently bill an API key; select the subscription lane with /login before choosing an account",
                    provider.label()
                );
                let account =
                    borg_provider::subscription_accounts::activate(auth, &args.account).await?;
                // The selected authority changed, so every usage and admission
                // value derived from the old one is stale.
                crate::provider_usage::clear_login_dependent_usage_caches().await;
                let providers = crate::provider_usage::refresh_provider_capability_usage(
                    &self.provider_capabilities,
                )
                .await;
                let accounts = providers
                    .iter()
                    .find(|capability| capability.provider == provider)
                    .map(|capability| capability.accounts.clone())
                    .unwrap_or_default();
                Ok(json!({
                    "provider": provider,
                    "active_account": account.name,
                    "accounts": accounts,
                    "providers": providers,
                    "instruction": "The next turn on this provider uses the selected account. Usage and reset times above are refreshed."
                }))
            }
            "web_search" => {
                let args: WebSearchArgs = serde_json::from_value(arguments)?;
                let provider = self
                    .web_search
                    .as_ref()
                    .context("web search is unavailable for this session")?;
                // Per-call choice, then the user's live `[search] backend`
                // setting; with neither, the service keeps its host default.
                let backend = match args.backend.as_deref() {
                    Some(backend) => Some(borg_search::SearchBackendChoice::parse(backend)?),
                    None => self.self_service.search_backend()?,
                };
                let request = borg_search::SearchRequest {
                    query: args.query,
                    max_results: args.max_results.unwrap_or(borg_search::DEFAULT_RESULTS),
                    include_domains: args.include_domains.unwrap_or_default(),
                    exclude_domains: args.exclude_domains.unwrap_or_default(),
                    backend,
                };
                Ok(serde_json::to_value(provider.search(request).await?)?)
            }
            "lsp_diagnostics" => {
                let args: LspPathArgs = serde_json::from_value(arguments)?;
                self.lsp.diagnostics(&args.path).await
            }
            "lsp_workspace_diagnostics" => {
                let args: LspWorkspaceDiagnosticsArgs = serde_json::from_value(arguments)?;
                self.lsp
                    .workspace_diagnostics_for_tool(args.path.as_deref())
                    .await
            }
            "lsp_hover" => {
                let args: LspPositionArgs = serde_json::from_value(arguments)?;
                self.lsp.hover(&args.path, args.line, args.character).await
            }
            "lsp_definition" => {
                let args: LspPositionArgs = serde_json::from_value(arguments)?;
                self.lsp
                    .definition(&args.path, args.line, args.character)
                    .await
            }
            "lsp_references" => {
                let args: LspPositionArgs = serde_json::from_value(arguments)?;
                self.lsp
                    .references(&args.path, args.line, args.character)
                    .await
            }
            "lsp_document_symbols" => {
                let args: LspPathArgs = serde_json::from_value(arguments)?;
                self.lsp.document_symbols(&args.path).await
            }
            "lsp_workspace_symbols" => {
                let args: LspWorkspaceSymbolArgs = serde_json::from_value(arguments)?;
                self.lsp.workspace_symbols(&args.query).await
            }
            name if is_shared_work_tool(name) => {
                self.shared_work
                    .as_ref()
                    .context("shared-work tools are disabled by session capabilities")?
                    .call(name, arguments)
                    .await
            }
            name if crate::self_service::is_tool(name) => self.self_service.call(name, arguments),
            // Boxed because reaching a capability re-enters this dispatch, and
            // an async fn that reaches itself needs a heap-allocated future.
            "capability" => {
                Box::pin(self.call_capability_by_name(arguments, workflow_cancel.clone())).await
            }
            name if is_autonomy_tool(name) => {
                let store = self
                    .autonomy
                    .as_ref()
                    .context("durable autonomous runtime is unavailable")?;
                call_autonomy_tool(store.as_ref(), self.actor_session_id, name, arguments).await
            }
            "read_skill" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    name: String,
                }
                let args: Args = serde_json::from_value(arguments)?;
                self.native_context().await?.read_skill(&args.name).await
            }
            "run_blu_workflow" => {
                ensure!(
                    workflow_approved
                        || self.runtime_permission == crate::PermissionMode::FullAccess,
                    "run_blu_workflow requires Full Access or an explicit approval"
                );
                self.run_blu_workflow(arguments, workflow_approved, workflow_cancel)
                    .await
            }
            other if other.starts_with("mcp__") || other.starts_with("mcp_") => {
                ensure!(
                    workflow_approved
                        || self.runtime_permission == crate::PermissionMode::FullAccess
                        || other == "mcp__borg__search_documents",
                    "external MCP requires Full Access or an explicit approval"
                );
                self.runtime_mcp_call_with_control(other, arguments, workflow_cancel)
                    .await
            }
            _ => {
                if !self.subagents_enabled {
                    bail!(
                        "{name} is disabled for this session: capabilities.subagents=false. This gate also covers messaging/discovery; provider login does not enable it. `borg capabilities` reads configuration defaults, not this running session."
                    );
                }
                let subagents = self
                    .subagents
                    .as_ref()
                    .context("subagent coordinator is disabled")?;
                if name == "wait_agent" {
                    let args: WaitAgentArgs = serde_json::from_value(arguments)?;
                    return subagents
                        .wait_for(
                            self.actor_session_id,
                            args.timeout(),
                            WaitSignals {
                                cancel: workflow_cancel,
                                input_pending: Some(self.input_pending.subscribe()),
                                input_reported: Some(Arc::clone(&self.input_reported)),
                            },
                        )
                        .await;
                }
                subagents
                    .call_tool_as(self.actor_session_id, name, arguments)
                    .await
            }
        }
    }

    /// Resolve what a `run_workflow` / `run_blu_extension` call will actually
    /// execute, so approval surfaces show the real program and arguments from
    /// the extension manifest instead of the tool name and an opaque
    /// `extension_id`/`name` pair. Returns `None` when the tool is not a
    /// workflow runner or the workflow is absent from the current snapshot;
    /// the call itself then fails with the precise error.
    pub(crate) fn describe_workflow_invocation(
        &self,
        tool_name: &str,
        arguments: &Value,
    ) -> Option<WorkflowInvocationDescription> {
        if !matches!(tool_name, "run_workflow" | "run_blu_extension") {
            return None;
        }
        let extension_id = arguments.get("extension_id")?.as_str()?;
        let name = arguments.get("name")?.as_str()?;
        let context = self.blu_workflows.as_ref()?;
        let workflow = (context.snapshot)()
            .into_iter()
            .find(|workflow| workflow.extension_id == extension_id && workflow.name == name)?;
        Some(describe_workflow_definition(&workflow, &context.root))
    }

    async fn run_workflow_definition(
        &self,
        context: &BluWorkflowToolContext,
        workflow: crate::BluWorkflowDefinition,
        workflow_id: Uuid,
        workflow_approved: bool,
        workflow_cancel: Option<CancellationToken>,
    ) -> Result<Value> {
        self.run_workflow_definition_with_arguments(
            context,
            workflow,
            workflow_id,
            Value::Object(Default::default()),
            workflow_approved,
            workflow_cancel,
        )
        .await
    }

    async fn run_workflow_definition_with_arguments(
        &self,
        context: &BluWorkflowToolContext,
        workflow: crate::BluWorkflowDefinition,
        workflow_id: Uuid,
        invocation_arguments: Value,
        workflow_approved: bool,
        workflow_cancel: Option<CancellationToken>,
    ) -> Result<Value> {
        let permission = if workflow_approved {
            crate::PermissionMode::FullAccess
        } else {
            context.permission
        };
        let runner = crate::blu_workflow::BluWorkflowRunner::new(
            context.session_id,
            context.store.clone(),
            context.autonomy.clone(),
            Some(self.clone()),
            context.processes.clone(),
            context.root.clone(),
            permission,
        )
        .with_extension_id(workflow.extension_id.clone())
        .with_invocation_arguments(invocation_arguments);
        let cancel = workflow_cancel.unwrap_or_default();
        if workflow.runtime == crate::WorkflowRuntime::Blu {
            let profile = crate::blu_workflow::embedded_source_profile(&workflow.entrypoint);
            return Ok(serde_json::to_value(
                runner
                    .run_with_profile(
                        crate::BluWorkflowRequest {
                            workflow_id,
                            name: format!("{}:{}", workflow.extension_id, workflow.name),
                            source: workflow.source,
                        },
                        profile,
                        cancel,
                    )
                    .await?,
            )?);
        }
        anyhow::ensure!(
            permission == crate::PermissionMode::FullAccess,
            "external workflow runtime {} requires full access or an explicit approval",
            workflow.runtime.label()
        );
        let command = workflow
            .command
            .clone()
            .unwrap_or_else(|| workflow.runtime.default_command().to_string());
        let artifact_hash = crate::blu_workflow::runtime_artifact_hash(&workflow);
        Ok(serde_json::to_value(
            runner
                .run_runtime_with_cancel(
                    crate::blu_workflow::RuntimeWorkflowRequest {
                        workflow_id,
                        name: format!("{}:{}", workflow.extension_id, workflow.name),
                        runtime: workflow.runtime,
                        artifact_hash,
                        command,
                        args: workflow.args,
                        entrypoint: workflow.entrypoint,
                        working_directory: workflow.working_directory,
                    },
                    cancel,
                )
                .await?,
        )?)
    }

    async fn run_blu_workflow(
        &self,
        arguments: Value,
        workflow_approved: bool,
        cancellation: Option<CancellationToken>,
    ) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            workflow_id: Uuid,
            name: String,
            source: String,
        }
        let args: Args = serde_json::from_value(arguments)?;
        let store = self
            .session_store()
            .context("durable session storage is unavailable to Blu workflows")?;
        let autonomy = store
            .autonomy_store()
            .await?
            .context("durable autonomy storage is unavailable to Blu workflows")?;
        let permission = if workflow_approved {
            crate::PermissionMode::FullAccess
        } else {
            self.runtime_permission
        };
        let runner = crate::blu_workflow::BluWorkflowRunner::new(
            self.actor_session_id,
            store,
            autonomy,
            Some(self.clone()),
            self.workflow_processes.clone(),
            self.runtime_root.clone(),
            permission,
        );
        Ok(serde_json::to_value(
            runner
                .run_with_cancel(
                    crate::BluWorkflowRequest {
                        workflow_id: args.workflow_id,
                        name: args.name,
                        source: args.source,
                    },
                    cancellation.unwrap_or_default(),
                )
                .await?,
        )?)
    }

    async fn run_persistent_runtime(
        &self,
        args: PersistentRuntimeArgs,
        workflow_approved: bool,
        cancellation: Option<CancellationToken>,
    ) -> Result<Value> {
        let runtime = args.runtime.as_deref().unwrap_or("python");
        let runtime: &'static str = match runtime {
            "python" => "python",
            "javascript" => "javascript",
            "typescript" => "typescript",
            other => bail!(
                "persistent runtime `{other}` is not available; use `python`, `javascript`, or `typescript`"
            ),
        };
        ensure!(
            self.runtime_permission == crate::PermissionMode::FullAccess || workflow_approved,
            "persistent runtime requires Full Access or an explicit approval"
        );
        if let Some(cancel) = cancellation.as_ref() {
            ensure!(
                !cancel.is_cancelled(),
                "persistent runtime was cancelled before execution; this request did not run"
            );
        }
        let runtime_worker = match runtime {
            "python" => {
                self.persistent_runtimes
                    .python_for_session(
                        self.actor_session_id,
                        &self.runtime_root,
                        self.session_store(),
                    )
                    .await
            }
            "javascript" | "typescript" => {
                self.persistent_runtimes
                    .bun_for_session(
                        self.actor_session_id,
                        &self.runtime_root,
                        self.session_store(),
                    )
                    .await
            }
            _ => unreachable!("persistent runtime was validated above"),
        };
        // Reject synchronous reentry before spawning a watcher: Tokio task
        // locals do not propagate into that new task.
        runtime_worker.ensure_not_reentrant()?;
        let cancellation = cancellation.unwrap_or_default().child_token();
        let parent_tool_call_id =
            crate::watch::action_tool_call_id().unwrap_or_else(|| Uuid::new_v4().to_string());
        let host = Arc::new(DispatcherRuntimeHost {
            parent_tool_call_id,
            session_id: self.actor_session_id,
            root: self.runtime_root.clone(),
            allow_effects: self.runtime_permission == crate::PermissionMode::FullAccess
                || workflow_approved,
            dispatcher: self.clone(),
            host_calls: Arc::new(AtomicUsize::new(0)),
            staged_attachments: Arc::new(std::sync::Mutex::new(Vec::new())),
            session_store: self.session_store(),
            runtime_worker_id: runtime_worker.worker_id(),
            process_cancellation: cancellation.clone(),
        });
        let timeout_ms = match (args.timeout_ms, self.resource_limits.as_ref()) {
            (Some(requested), Some(limits)) => Some(requested.min(limits.max_runtime_execution_ms)),
            (None, Some(limits)) => Some(limits.max_runtime_execution_ms),
            (requested, None) => requested,
        };
        let execution = crate::persistent_runtime::inherit_runtime_host_call_chain(async move {
            let mut value = serde_json::to_value(
                runtime_worker
                    .execute_as(runtime, &args.code, timeout_ms, host.clone(), Some(cancellation))
                    .await
                    .map_err(|error| anyhow::anyhow!(
                        "{error:#}\nRuntime dispatched {} host call(s); completed or in-flight effects may remain. \
                         Inspect query_history for nested tool receipts with parent_tool_call_id={}, \
                         then verify affected state (for example list_agents or get_message_status) \
                         before resuming only unfinished work. Direct code effects may not have tool receipts.",
                        host.host_calls.load(Ordering::Relaxed),
                        host.parent_tool_call_id,
                    ))?,
            )?;
            let staged = std::mem::take(
                &mut *host
                    .staged_attachments
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
            if !staged.is_empty()
                && let Some(object) = value.as_object_mut()
            {
                let key = crate::native_harness::TOOL_RESULT_ATTACHMENTS_KEY;
                match object.get_mut(key).and_then(Value::as_array_mut) {
                    Some(existing) => existing.extend(staged),
                    None => {
                        object.insert(key.to_string(), Value::Array(staged));
                    }
                }
            }
            Ok(value)
        });
        execution.await
    }
}

#[derive(Clone)]
struct DispatcherRuntimeHost {
    /// This `runtime_exec` call: Borg calls its code makes are its steps.
    parent_tool_call_id: String,
    session_id: Uuid,
    root: PathBuf,
    allow_effects: bool,
    dispatcher: AgentToolDispatcher,
    host_calls: Arc<AtomicUsize>,
    staged_attachments: Arc<std::sync::Mutex<Vec<Value>>>,
    session_store: Option<std::sync::Arc<dyn crate::SessionStore>>,
    runtime_worker_id: Uuid,
    process_cancellation: CancellationToken,
}

impl DispatcherRuntimeHost {
    async fn call_catalog_tool(&self, name: &str, arguments: Value) -> Result<Value> {
        self.dispatcher
            .call_from_command(
                self.parent_tool_call_id.clone(),
                name,
                arguments,
                self.allow_effects,
                Some(self.process_cancellation.clone()),
            )
            .await
    }

    fn ensure_effects(&self) -> Result<()> {
        ensure!(
            self.allow_effects,
            "persistent runtime host mutation requires Full Access or an approved runtime call"
        );
        Ok(())
    }
}

#[async_trait::async_trait]
impl RuntimeHost for DispatcherRuntimeHost {
    async fn call(&self, operation: &str, arguments: Value) -> Result<Value> {
        self.host_calls.fetch_add(1, Ordering::Relaxed);
        match operation {
            "borg_tool" => {
                let args: RuntimeBorgToolArgs = serde_json::from_value(arguments)?;
                self.call_catalog_tool(&args.name, args.arguments).await
            }
            "capabilities" => {
                let specs = self.dispatcher.catalog_specs().await?;
                Ok(match arguments.get("query").and_then(Value::as_str) {
                    Some(query) => Value::Array(crate::capability_catalog::search(
                        &specs,
                        query,
                        arguments.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize,
                    )),
                    None => Value::Array(specs),
                })
            }
            "mcp_tools" => self.dispatcher.runtime_mcp_tools().await,
            "mcp_call" => {
                let args: RuntimeMcpCallArgs = serde_json::from_value(arguments)?;
                if args.name != "mcp__borg__search_documents" {
                    self.ensure_effects()?;
                }
                self.call_catalog_tool(&args.name, args.arguments).await
            }
            "inspect_image" => {
                #[derive(Deserialize)]
                struct InspectImageArgs {
                    paths: Vec<String>,
                }
                const MAX_MODEL_IMAGE_BYTES: usize = 6 * 1024 * 1024 / 4 * 3;
                const MAX_SOURCE_IMAGE_BYTES: u64 = 50 * 1024 * 1024;
                let args: InspectImageArgs = serde_json::from_value(arguments)?;
                ensure!(
                    !args.paths.is_empty(),
                    "borg.image requires at least one image path"
                );
                let base = self
                    .dispatcher
                    .shell_directory
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
                    .unwrap_or_else(|| self.root.clone());
                let mut summaries = Vec::with_capacity(args.paths.len());
                let mut attachments = Vec::with_capacity(args.paths.len());
                for raw in args.paths {
                    let candidate = Path::new(&raw);
                    let source = if candidate.is_absolute() {
                        candidate.to_path_buf()
                    } else {
                        base.join(candidate)
                    };
                    let meta = tokio::fs::metadata(&source)
                        .await
                        .with_context(|| format!("image not found: {}", source.display()))?;
                    ensure!(
                        meta.is_file(),
                        "image must be a regular file: {}",
                        source.display()
                    );
                    ensure!(
                        meta.len() <= MAX_SOURCE_IMAGE_BYTES,
                        "image exceeds 50 MiB: {}",
                        source.display()
                    );
                    let mut bytes = tokio::fs::read(&source)
                        .await
                        .with_context(|| format!("read image {}", source.display()))?;
                    let sniff = |data: &[u8]| match image_extension(data) {
                        Some("png") => Some("image/png"),
                        Some("jpg") => Some("image/jpeg"),
                        _ => None,
                    };
                    ensure!(
                        sniff(&bytes).is_some(),
                        "expected PNG or JPEG content: {}",
                        source.display()
                    );
                    if bytes.len() > MAX_MODEL_IMAGE_BYTES {
                        let original = bytes;
                        bytes = tokio::task::spawn_blocking(move || {
                            fit_image(&original, MAX_MODEL_IMAGE_BYTES)
                        })
                        .await
                        .context("image fitting worker panicked")??;
                    }
                    let media_type = sniff(&bytes).context("fitted image must be PNG or JPEG")?;
                    let byte_len = bytes.len();
                    let encoded =
                        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes);
                    attachments.push(json!({
                        "media_type": media_type,
                        "data_base64": encoded,
                    }));
                    summaries.push(json!({
                        "path": source.display().to_string(),
                        "media_type": media_type,
                        "bytes": byte_len,
                    }));
                }
                self.staged_attachments
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .extend(attachments);
                Ok(json!({
                    "attached_images": summaries.len(),
                    "images": summaries,
                    "visibility": "model_only (not shown to the human; call borg.show_image to display in the transcript)",
                }))
            }
            "history" => {
                let query: crate::SessionHistoryQuery = serde_json::from_value(arguments)?;
                let store = self
                    .session_store
                    .as_ref()
                    .context("lossless session history is unavailable for this runtime")?;
                Ok(serde_json::to_value(
                    store.query_history(self.session_id, query).await?,
                )?)
            }
            "history_index" => {
                let args: HistoryIndexArgs = serde_json::from_value(arguments)?;
                let store = self
                    .session_store
                    .as_ref()
                    .context("lossless session history is unavailable for this runtime")?;
                history_index_response(store.as_ref(), self.session_id, args).await
            }
            "plugin_store" => {
                let is_mutation = arguments.get("op").and_then(Value::as_str) == Some("commit");
                if is_mutation {
                    self.ensure_effects()?;
                }
                let backend = self
                    .session_store
                    .as_ref()
                    .context("extension storage is unavailable for this session")?
                    .plugin_backend();
                crate::plugin_store::call(
                    backend.as_ref(),
                    self.session_id,
                    &self.root,
                    None,
                    arguments,
                )
                .await
            }
            "retrieval_adapter" => {
                let id = arguments
                    .get("id")
                    .and_then(Value::as_str)
                    .context("retrieval adapter id is required")?;
                self.dispatcher
                    .call("read_retrieval_adapter", json!({ "id": id }))
                    .await
            }
            "harness" => {
                self.dispatcher
                    .call_from_command(
                        self.parent_tool_call_id.clone(),
                        "harness",
                        arguments,
                        self.allow_effects,
                        Some(self.process_cancellation.clone()),
                    )
                    .await
            }
            "runtime_status" => {
                let store = self
                    .session_store
                    .as_ref()
                    .context("durable runtime manifests are unavailable for this session")?;
                Ok(json!({
                    "manifest": store.runtime_manifest(self.session_id).await?,
                    "checkpoints": store.list_runtime_checkpoints(self.session_id, 100).await?,
                }))
            }
            "runtime_checkpoint" => {
                self.ensure_effects()?;
                let key = arguments
                    .get("key")
                    .and_then(Value::as_str)
                    .context("runtime checkpoint key is required")?;
                let state = arguments
                    .get("state")
                    .cloned()
                    .context("runtime checkpoint state is required")?;
                let store = self
                    .session_store
                    .as_ref()
                    .context("durable runtime checkpoints are unavailable for this session")?;
                Ok(serde_json::to_value(
                    store
                        .save_runtime_checkpoint(
                            self.session_id,
                            self.runtime_worker_id,
                            key,
                            &state,
                        )
                        .await?,
                )?)
            }
            "runtime_restore" => {
                let key = arguments.get("key").and_then(Value::as_str);
                let store = self
                    .session_store
                    .as_ref()
                    .context("durable runtime checkpoints are unavailable for this session")?;
                let checkpoint = store
                    .runtime_checkpoint(self.session_id, key)
                    .await?
                    .with_context(|| {
                        key.map_or_else(
                            || "runtime has no durable checkpoint".to_string(),
                            |key| format!("runtime checkpoint `{key}` does not exist"),
                        )
                    })?;
                Ok(serde_json::to_value(checkpoint)?)
            }
            other => self.call_catalog_tool(other, arguments).await,
        }
    }
}

pub(crate) async fn history_index_response(
    store: &dyn crate::SessionStore,
    session_id: Uuid,
    args: HistoryIndexArgs,
) -> Result<Value> {
    const MAX_PAGE_BYTES: usize = 768 * 1024;
    let after_sequence = args.after_sequence.unwrap_or(0);
    let limit = args.limit.unwrap_or(1_000).clamp(1, 1_000);
    let fetched_documents = store
        .history_index_documents_after(session_id, after_sequence, limit)
        .await?;
    let fetched_count = fetched_documents.len();
    let mut documents = fetched_documents;
    let mut oversized_document = None;
    while serde_json::to_vec(&documents)?.len() > MAX_PAGE_BYTES {
        if documents.len() == 1 {
            oversized_document = documents.pop().map(|document| {
                json!({
                    "document_id": document.document_id,
                    "event_id": document.event_id,
                    "sequence": document.sequence,
                    "content_bytes": document.content.len(),
                })
            });
            break;
        }
        documents.pop();
    }
    let next_after_sequence = documents
        .last()
        .map_or(after_sequence, |document| document.sequence);
    let page_truncated = documents.len() < fetched_count;
    let has_more = page_truncated || documents.len() == limit;
    let page_bytes = serde_json::to_vec(&documents)?.len();
    Ok(json!({
        "documents": documents,
        "after_sequence": after_sequence,
        "next_after_sequence": next_after_sequence,
        "has_more": has_more,
        "page_bytes": page_bytes,
        "page_truncated": page_truncated,
        "oversized_document": oversized_document,
    }))
}

impl SharedWorkToolContext {
    async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        match name {
            "list_shared_work" => {
                let args: ListSharedWorkArgs = serde_json::from_value(arguments)?;
                let limit = args.limit.unwrap_or(200).clamp(1, 1_000);
                let events = self
                    .store
                    .replay(
                        self.workspace_id,
                        self.participant_id,
                        args.after_sequence.unwrap_or(0),
                        limit,
                    )
                    .await?
                    .into_iter()
                    .filter(|event| is_shared_work_event(&event.kind))
                    .collect::<Vec<_>>();
                let snapshot = self
                    .store
                    .work_items(self.workspace_id, self.participant_id, None)
                    .await?;
                anyhow::ensure!(
                    args.expected_revision
                        .is_none_or(|revision| revision == snapshot.revision),
                    "shared work changed during pagination; restart from offset 0"
                );
                let total = snapshot.items.len();
                let offset = args.offset.unwrap_or(0).min(total);
                let next = offset.saturating_add(limit).min(total);
                let items: Vec<_> = snapshot
                    .items
                    .into_iter()
                    .skip(offset)
                    .take(limit)
                    .collect();
                Ok(
                    json!({ "items": items, "revision": snapshot.revision, "offset": offset,
                    "next_offset": (next < total).then_some(next), "total": total, "events": events }),
                )
            }
            "create_shared_work" => {
                let args: CreateSharedWorkArgs = serde_json::from_value(arguments)?;
                let key = required_idempotency_key(&args.idempotency_key)?;
                let work = SharedWork {
                    id: self.stable_object_id("work", &key),
                    title: required_tool_text("title", &args.title)?,
                    detail: optional_tool_text(args.detail),
                    assignee_id: self.resolve_work_assignee(args.assignee.as_deref()).await?,
                    status: args.status.unwrap_or_default(),
                    position: args.position.unwrap_or_default(),
                    parent_id: args.parent_id,
                    blocked_reason: optional_tool_text(args.blocked_reason),
                };
                let mut result = self
                    .append(
                        key,
                        WorkspaceEventKind::WorkCreated {
                            work,
                            mode: DeliveryMode::Notify,
                        },
                    )
                    .await?;
                result["event_id"] = result["id"].clone();
                result["work"] = result["kind"]["work"].clone();
                result["id"] = result["work"]["id"].clone();
                Ok(result)
            }
            "assign_shared_work" => {
                let args: AssignSharedWorkArgs = serde_json::from_value(arguments)?;
                Ok(serde_json::to_value(
                    self.store
                        .assign_work(
                            self.workspace_id,
                            self.participant_id,
                            args.work_id,
                            self.resolve_work_assignee(args.assignee.as_deref()).await?,
                            args.expected_assignment_id,
                            required_idempotency_key(&args.idempotency_key)?,
                        )
                        .await?,
                )?)
            }
            "update_shared_work" => {
                let args: UpdateSharedWorkArgs = serde_json::from_value(arguments)?;
                Ok(serde_json::to_value(
                    self.store
                        .update_work(
                            self.workspace_id,
                            self.participant_id,
                            args.work_id,
                            args.expected_revision,
                            args.patch,
                            required_idempotency_key(&args.idempotency_key)?,
                        )
                        .await?,
                )?)
            }
            "claim_shared_work" => {
                let args: ClaimSharedWorkArgs = serde_json::from_value(arguments)?;
                self.append(
                    required_idempotency_key(&args.idempotency_key)?,
                    WorkspaceEventKind::WorkClaimed {
                        claim: AtomicWorkClaim {
                            work_id: args.work_id,
                            claimant_id: self.participant_id,
                            expected_claim_id: args.expected_claim_id,
                        },
                        mode: DeliveryMode::Notify,
                    },
                )
                .await
            }
            "declare_work_dependency" => {
                let args: DeclareWorkDependencyArgs = serde_json::from_value(arguments)?;
                self.append(
                    required_idempotency_key(&args.idempotency_key)?,
                    WorkspaceEventKind::DependencyDeclared {
                        dependency: WorkDependency {
                            work_id: args.work_id,
                            depends_on_work_id: args.depends_on_work_id,
                        },
                        mode: DeliveryMode::Notify,
                    },
                )
                .await
            }
            "publish_workspace_artifact" => {
                let args: PublishWorkspaceArtifactArgs = serde_json::from_value(arguments)?;
                let key = required_idempotency_key(&args.idempotency_key)?;
                let artifact = WorkspaceArtifact {
                    id: self.stable_object_id("artifact", &key),
                    work_id: args.work_id,
                    name: required_tool_text("name", &args.name)?,
                    media_type: optional_tool_text(args.media_type),
                    uri: required_tool_text("uri", &args.uri)?,
                    content_hash: optional_tool_text(args.content_hash),
                };
                self.append(
                    key,
                    WorkspaceEventKind::ArtifactPublished {
                        artifact,
                        mode: DeliveryMode::Notify,
                    },
                )
                .await
            }
            "record_workspace_decision" => {
                let args: RecordWorkspaceDecisionArgs = serde_json::from_value(arguments)?;
                let key = required_idempotency_key(&args.idempotency_key)?;
                let decision = WorkspaceDecision {
                    id: self.stable_object_id("decision", &key),
                    subject: required_tool_text("subject", &args.subject)?,
                    outcome: required_tool_text("outcome", &args.outcome)?,
                    rationale: optional_tool_text(args.rationale),
                };
                self.append(
                    key,
                    WorkspaceEventKind::DecisionRecorded {
                        decision,
                        mode: DeliveryMode::Notify,
                    },
                )
                .await
            }
            "request_work_review" => {
                let args: RequestWorkReviewArgs = serde_json::from_value(arguments)?;
                let key = required_idempotency_key(&args.idempotency_key)?;
                let request = WorkspaceReviewRequest {
                    id: self.stable_object_id("review-request", &key),
                    work_id: args.work_id,
                    requested_reviewer_id: args.requested_reviewer_id,
                    instructions: optional_tool_text(args.instructions),
                };
                self.append(
                    key,
                    WorkspaceEventKind::ReviewRequested {
                        request,
                        mode: DeliveryMode::Notify,
                    },
                )
                .await
            }
            "record_work_review" => {
                let args: RecordWorkReviewArgs = serde_json::from_value(arguments)?;
                let review = WorkReview {
                    work_id: args.work_id,
                    reviewer_id: self.participant_id,
                    verdict: required_tool_text("verdict", &args.verdict)?,
                    detail: optional_tool_text(args.detail),
                };
                self.append(
                    required_idempotency_key(&args.idempotency_key)?,
                    WorkspaceEventKind::ReviewRecorded {
                        review,
                        mode: DeliveryMode::Notify,
                    },
                )
                .await
            }
            "add_workspace_reference" => {
                let args: AddWorkspaceReferenceArgs = serde_json::from_value(arguments)?;
                let key = required_idempotency_key(&args.idempotency_key)?;
                let reference = WorkspaceReference {
                    id: self.stable_object_id("reference", &key),
                    label: required_tool_text("label", &args.label)?,
                    target: required_tool_text("target", &args.target)?,
                };
                self.append(
                    key,
                    WorkspaceEventKind::ReferenceAdded {
                        reference,
                        mode: DeliveryMode::Notify,
                    },
                )
                .await
            }
            "record_workspace_provenance" => {
                let args: RecordWorkspaceProvenanceArgs = serde_json::from_value(arguments)?;
                let provenance = Provenance {
                    subject_id: args.subject_id,
                    source_kind: required_tool_text("source_kind", &args.source_kind)?,
                    source_id: required_tool_text("source_id", &args.source_id)?,
                    detail: optional_tool_text(args.detail),
                };
                self.append(
                    required_idempotency_key(&args.idempotency_key)?,
                    WorkspaceEventKind::ProvenanceRecorded {
                        provenance,
                        mode: DeliveryMode::Notify,
                    },
                )
                .await
            }
            other => bail!("unknown shared-work tool: {other}"),
        }
    }

    fn stable_object_id(&self, kind: &str, idempotency_key: &str) -> Uuid {
        Uuid::new_v5(
            &self.workspace_id,
            format!("{kind}:{}:{idempotency_key}", self.participant_id).as_bytes(),
        )
    }

    async fn append(&self, idempotency_key: String, kind: WorkspaceEventKind) -> Result<Value> {
        let appended = self
            .store
            .append(WorkspaceEvent {
                id: Uuid::new_v4(),
                workspace_id: self.workspace_id,
                sequence: 0,
                author_id: self.participant_id,
                idempotency_key,
                created_at: Utc::now(),
                kind,
            })
            .await?;
        Ok(serde_json::to_value(appended)?)
    }
}

fn is_shared_work_tool(name: &str) -> bool {
    matches!(
        name,
        "list_shared_work"
            | "create_shared_work"
            | "assign_shared_work"
            | "update_shared_work"
            | "claim_shared_work"
            | "declare_work_dependency"
            | "publish_workspace_artifact"
            | "record_workspace_decision"
            | "request_work_review"
            | "record_work_review"
            | "add_workspace_reference"
            | "record_workspace_provenance"
    )
}

fn is_shared_work_event(kind: &WorkspaceEventKind) -> bool {
    matches!(
        kind,
        WorkspaceEventKind::WorkCreated { .. }
            | WorkspaceEventKind::WorkAssigned { .. }
            | WorkspaceEventKind::WorkUpdated { .. }
            | WorkspaceEventKind::WorkPlanUpdated { .. }
            | WorkspaceEventKind::WorkPlanMigrated { .. }
            | WorkspaceEventKind::ArtifactPublished { .. }
            | WorkspaceEventKind::DecisionRecorded { .. }
            | WorkspaceEventKind::WorkClaimed { .. }
            | WorkspaceEventKind::DependencyDeclared { .. }
            | WorkspaceEventKind::ReviewRequested { .. }
            | WorkspaceEventKind::ReviewRecorded { .. }
            | WorkspaceEventKind::ReferenceAdded { .. }
            | WorkspaceEventKind::ProvenanceRecorded { .. }
    )
}

struct SubagentEntry {
    snapshot: SubagentSnapshot,
    commands: Option<mpsc::Sender<HostCommand>>,
    control: Option<(mpsc::Sender<HostCommand>, crate::SessionInterrupt)>,
    inbox: Vec<TeamInboxMessage>,
    /// Restored children are metadata-only until an explicit child-directed
    /// action wakes them. This prevents resuming an idle root from silently
    /// starting providers in the background.
    dormant: bool,
    /// A child journal manifest (or legacy parent snapshot) establishes worker
    /// admission. A pre-admission spawn failure is only a failed operation.
    admitted: bool,
}

struct SubagentTable {
    root_session_id: Uuid,
    max_children: usize,
    entries: HashMap<Uuid, SubagentEntry>,
    task_names: HashMap<String, Uuid>,
    /// Set while the root shuts down: the children that were mid-task. A
    /// child that exits then is parked with its parent, not stopped.
    parking: Option<HashSet<Uuid>>,
    /// Children restored as parked mid-task or with watchers that died with
    /// their previous actor, woken with the message once restore is recorded.
    resume_after_restore: Vec<(Uuid, String)>,
}

/// A child parked idle when its parent shut down.
const PARKED_WITH_PARENT: &str = "Paused with the parent session; follow up to wake";
/// A child parked in the middle of a task; restore wakes it to continue.
const PARKED_MID_TASK: &str = "Paused mid-task with the parent session; resumes when it restarts";
/// Journals written before explicit lifecycle used this for a child parked
/// by a store pool timeout.
const PARKED_STORE_BUSY: &str =
    "Paused: the session store was busy (pool timed out); follow up to wake";
/// A child whose actor stopped because it lost the session store connection.
const PARKED_STORE_LOST: &str = "Paused: lost the session store connection; resumes automatically";
const RESUME_AFTER_STORE_LOSS: &str = "Borg lost its session database connection while you were working on your assigned task, which cut off your last turn. Continue the task from where you left off; your conversation and workspace are intact.";
/// Time for the store to come back before the parked child is resumed.
const STORE_LOSS_RESUME_DELAY: Duration = Duration::from_secs(5);
const RESUME_AFTER_RESTART: &str = "Borg restarted while you were working on your assigned task, which cut off your last turn. Continue the task from where you left off; your conversation and workspace are intact.";

impl SubagentTable {
    /// The configured worker concurrency wins over the launch-time value, so
    /// raising or lowering it takes effect for long-lived teams immediately.
    fn max_children(&self) -> usize {
        #[cfg(not(test))]
        if let Some(limit) = crate::self_service::live_worker_concurrency() {
            return limit;
        }
        self.max_children
    }

    fn reserve(&mut self, task_name: &str, launch: &LaunchSession) -> Result<SubagentSnapshot> {
        self.reserve_as(self.root_session_id, task_name, launch)
    }

    fn reserve_as(
        &mut self,
        parent_session_id: Uuid,
        task_name: &str,
        launch: &LaunchSession,
    ) -> Result<SubagentSnapshot> {
        let name = canonical_task_name(task_name)?;
        let task_name = format!(
            "{}/{}",
            self.task_name(parent_session_id)?,
            name.strip_prefix("/root/").unwrap()
        );
        if self.task_names.contains_key(&task_name) {
            bail!(
                "subagent task name already exists: {task_name}; use followup_task to give it more work"
            );
        }
        let active = self
            .entries
            .values()
            .filter(|entry| entry.snapshot.status.consumes_concurrency_slot() && !entry.dormant)
            .count();
        let max_children = self.max_children();
        if active >= max_children {
            bail!("subagent concurrency limit reached ({max_children})");
        }
        let now = Utc::now();
        let snapshot = SubagentSnapshot {
            session_id: Uuid::new_v4(),
            parent_session_id,
            task_name: task_name.clone(),
            status: SubagentStatus::Starting,
            lifecycle: Some(SubagentLifecycle::Starting),
            source: Some(SubagentSourceCursor {
                child_sequence: 0,
                revision: 1,
            }),
            provider: launch.provider,
            model: launch.model.clone(),
            effort: launch.effort.clone(),
            fast: launch.fast.unwrap_or(false),
            ultrafast: launch.ultrafast.unwrap_or(false),
            desktop: launch.capabilities.desktop,
            cwd: launch.cwd.clone(),
            created_at: now,
            updated_at: now,
            detail: None,
            final_text: None,
            usage: SubagentUsage::default(),
            interrupted_by: None,
        };
        self.task_names.insert(task_name, snapshot.session_id);
        self.entries.insert(
            snapshot.session_id,
            SubagentEntry {
                snapshot: snapshot.clone(),
                commands: None,
                control: None,
                inbox: Vec::new(),
                dormant: false,
                admitted: false,
            },
        );
        Ok(snapshot)
    }

    fn resolve(&self, target: &str) -> Result<Uuid> {
        let target = target.trim();
        if target == "/root" || target == "root" {
            return Ok(self.root_session_id);
        }
        // A team participant has the same durable id as its session, but no
        // independent control socket/process. Resolve it through this table
        // before directory liveness checks, just like session: and team paths.
        let session_id = target
            .strip_prefix("session:")
            .or_else(|| target.strip_prefix("participant:"))
            .unwrap_or(target);
        if let Ok(id) = Uuid::parse_str(session_id)
            && (id == self.root_session_id || self.entries.contains_key(&id))
        {
            return Ok(id);
        }
        let canonical = if target.starts_with('/') {
            target.to_string()
        } else {
            format!("/root/{target}")
        };
        self.task_names
            .get(&canonical)
            .copied()
            .ok_or_else(|| anyhow::anyhow!("unknown subagent target: {target}"))
    }

    fn task_name(&self, session_id: Uuid) -> Result<String> {
        if session_id == self.root_session_id {
            return Ok("/root".to_string());
        }
        self.entries
            .get(&session_id)
            .map(|entry| entry.snapshot.task_name.clone())
            .ok_or_else(|| anyhow::anyhow!("session {session_id} is not part of this agent team"))
    }

    fn snapshots(&self) -> Vec<SubagentSnapshot> {
        let mut agents = self
            .entries
            .values()
            .map(|entry| entry.snapshot.clone())
            .collect::<Vec<_>>();
        agents.sort_by(|left, right| left.task_name.cmp(&right.task_name));
        agents
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct TeamInboxMessage {
    pub message_id: Uuid,
    pub text: String,
    pub report_text: String,
    pub sender_session_id: Uuid,
    pub delivery: PromptDelivery,
    /// The sender asked for a turn, not just to be read at the next boundary.
    pub wake: bool,
    /// Verified local files for this message's images, ready to hand to the
    /// recipient's prompt. Resolved from durable digests, never from a path
    /// the sender supplied.
    pub attachments: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct TeamMessageOptions {
    pub delivery: Option<PromptDelivery>,
    pub mentions: Vec<StructuredMention>,
    pub reply_to_message_id: Option<Uuid>,
    /// Durable references to images captured from the sender before routing.
    pub attachments: Vec<MessageAttachment>,
    /// Stable sender-scoped key for durable batch message retries.
    pub idempotency_key: Option<String>,
}

/// A session's unanswered followup_tasks, and the latest team messages counted
/// as answers (bounded) so one message is never counted twice.
#[derive(Default)]
struct AwaitingReplies {
    outstanding: usize,
    answered: std::collections::VecDeque<Uuid>,
}
const AWAITING_REPLY_MEMORY: usize = 64;

struct RoutedTeamMessage {
    receipt: Option<WorkspaceMessageReceipt>,
    dispatched_locally: bool,
    relay_pending: bool,
    /// Queued in an idle child's inbox, which it reads only once woken.
    awaiting_wake: bool,
}

#[derive(Clone)]
enum PeerConsultationOutcome {
    Completed(String),
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct PeerRotation {
    pub archived: Option<SubagentSnapshot>,
    pub replacement: SubagentSnapshot,
}

/// Borg-native child sessions for one root CLI session.
///
/// Each child reuses the canonical session actor with its own provider context
/// and store identity. This layer only owns topology, bounded admission, messaging,
/// and the event projection consumed by terminal and Remote adapters.
#[derive(Clone)]
pub struct SubagentCoordinator {
    journal_root: PathBuf,
    root_session_id: Uuid,
    root_launch: LaunchSession,
    director: tokio::sync::watch::Sender<crate::TeamDirector>,
    root_commands: Arc<RwLock<Option<mpsc::Sender<HostCommand>>>>,
    executor: Arc<dyn crate::AgentTurnExecutor>,
    store: Arc<dyn SessionStore>,
    workspace_store: Arc<OnceCell<Arc<dyn WorkspaceStore>>>,
    table: Arc<Mutex<SubagentTable>>,
    activity_tx: broadcast::Sender<SubagentActivity>,
    root_inbox: Arc<Mutex<Vec<TeamInboxMessage>>>,
    /// Wakes the root's inbox sweep when a child queues a report for it.
    root_inbox_queued: Arc<tokio::sync::Notify>,
    root_message_tx: broadcast::Sender<TeamInboxMessage>,
    root_message_dispatches: Arc<Mutex<HashMap<Uuid, Instant>>>,
    projected_root_messages: Arc<Mutex<HashSet<Uuid>>>,
    /// Per session, the followup_tasks it sent that have not been answered.
    /// Each team message reaching the session answers at most one, so a
    /// session that asked three peers keeps waiting after the first reply,
    /// and a reply is acted on instead of filed as a queued report.
    awaiting_reply: Arc<std::sync::Mutex<HashMap<Uuid, AwaitingReplies>>>,
    consultation_lock: Arc<Mutex<()>>,
    configure_lock: Arc<Mutex<()>>,
    configuration_tx: broadcast::Sender<(Uuid, Uuid, std::result::Result<(), String>)>,
    wait_cursors: Arc<Mutex<HashMap<Uuid, wait::WaitCursor>>>,
}

/// Teams whose root actor failed while child actors were still running, by
/// root session. A session host retries a failed root inside the same process;
/// the retry must adopt these children rather than restore them, because their
/// actors still hold the writer leases and keep working.
static RETAINED_TEAMS: std::sync::LazyLock<std::sync::Mutex<HashMap<Uuid, SubagentCoordinator>>> =
    std::sync::LazyLock::new(Default::default);

/// How far a team broadcast reaches.
///
/// `ActiveTeam` is the root plus the workers currently running; it is what
/// `/team` means. `Workspace` is the durable workspace-wide audience, which
/// also reaches independent sessions and remote-synced participants, and is a
/// different promise from "tell the team".
#[derive(Clone, Copy)]
pub enum TeamBroadcastReach {
    ActiveTeam,
    Workspace,
}

impl SubagentCoordinator {
    pub fn new_with_store_and_executor(
        journal_root: impl Into<PathBuf>,
        root_session_id: Uuid,
        root_launch: LaunchSession,
        max_children: usize,
        executor: Arc<dyn crate::AgentTurnExecutor>,
        store: Arc<dyn SessionStore>,
    ) -> Result<Self> {
        if max_children == 0 {
            bail!("subagent concurrency limit must be positive");
        }
        let (activity_tx, _) = broadcast::channel(512);
        let (root_message_tx, _) = broadcast::channel(128);
        let (director, _) = tokio::sync::watch::channel(crate::TeamDirector {
            session_id: root_session_id,
            path: "/root".into(),
            epoch: 0,
        });
        Ok(Self {
            journal_root: journal_root.into(),
            root_session_id,
            root_launch,
            director,
            root_commands: Arc::new(RwLock::new(None)),
            executor,
            store,
            workspace_store: Arc::new(OnceCell::new()),
            table: Arc::new(Mutex::new(SubagentTable {
                root_session_id,
                max_children,
                entries: HashMap::new(),
                task_names: HashMap::new(),
                parking: None,
                resume_after_restore: Vec::new(),
            })),
            activity_tx,
            root_inbox: Arc::new(Mutex::new(Vec::new())),
            root_inbox_queued: Arc::new(tokio::sync::Notify::new()),
            root_message_tx,
            root_message_dispatches: Arc::new(Mutex::new(HashMap::new())),
            projected_root_messages: Arc::new(Mutex::new(HashSet::new())),
            awaiting_reply: Arc::new(std::sync::Mutex::new(HashMap::new())),
            consultation_lock: Arc::new(Mutex::new(())),
            configure_lock: Arc::new(Mutex::new(())),
            configuration_tx: broadcast::channel(16).0,
            wait_cursors: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Keep a team whose root actor failed reachable for the root's next actor
    /// in this process, when any child actor is still running.
    pub(crate) async fn retain_live_children(&self) {
        let live = self
            .table
            .lock()
            .await
            .entries
            .values()
            .any(|entry| entry.commands.is_some());
        if live {
            RETAINED_TEAMS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(self.root_session_id, self.clone());
        }
    }

    /// The team a failed previous actor of this root left running, if any.
    pub(crate) fn take_retained(root_session_id: Uuid) -> Option<Self> {
        RETAINED_TEAMS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&root_session_id)
    }

    pub(crate) fn is_root_session(&self, session_id: Uuid) -> bool {
        self.root_session_id == session_id
    }

    pub fn director(&self) -> crate::TeamDirector {
        self.director.borrow().clone()
    }

    pub(crate) fn subscribe_director(&self) -> tokio::sync::watch::Receiver<crate::TeamDirector> {
        self.director.subscribe()
    }

    pub(crate) fn is_director(&self, session_id: Uuid) -> bool {
        self.director().session_id == session_id
    }

    pub(crate) fn require_director(&self, actor: Uuid) -> Result<()> {
        let director = self.director();
        ensure!(
            actor == director.session_id,
            "only the director may perform this action; authority is {} at epoch {}",
            director.path,
            director.epoch
        );
        Ok(())
    }

    pub(crate) fn attach_root_commands(&self, commands: mpsc::Sender<HostCommand>) {
        *self
            .root_commands
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(commands);
    }

    /// The physical host serializes this validation and the durable change event.
    pub(crate) async fn prepare_promotion(
        &self,
        target: &str,
        expected_epoch: u64,
    ) -> Result<crate::TeamDirector> {
        let current = self.director();
        ensure!(
            current.epoch == expected_epoch,
            "director changed: {} at epoch {}; refresh and retry /promote",
            current.path,
            current.epoch
        );
        let (id, path) = {
            let table = self.table.lock().await;
            let id = table.resolve(target)?;
            if id == current.session_id {
                return Ok(current);
            }
            if let Some(entry) = table.entries.get(&id) {
                ensure!(
                    entry.snapshot.status != SubagentStatus::Failed,
                    "cannot promote a failed agent"
                );
            }
            (id, table.task_name(id)?)
        };
        let state = self.store.state(id).await?;
        ensure!(
            state.status != Some(SessionStatus::Failed),
            "cannot promote a failed agent"
        );
        ensure!(
            !state
                .first_prompt
                .as_deref()
                .is_some_and(|text| text.starts_with("You are a scout subagent.")),
            "scouts cannot be promoted"
        );
        ensure!(
            state
                .effective_capabilities
                .as_ref()
                .is_some_and(|caps| caps.director_eligible
                    && caps.active.contains(&crate::SessionCapability::Subagents)),
            "agent has a restricted role or is not ready for promotion"
        );
        Ok(crate::TeamDirector {
            session_id: id,
            path,
            epoch: current
                .epoch
                .checked_add(1)
                .context("director epoch exhausted")?,
        })
    }

    pub(crate) fn apply_director(&self, director: crate::TeamDirector) {
        self.director.send_replace(director);
    }

    pub(crate) async fn authorize_control(&self, actor: Uuid, target: Uuid) -> Result<()> {
        self.table.lock().await.task_name(actor)?;
        self.table.lock().await.task_name(target)?;
        let director = self.director();
        if actor == target || actor == director.session_id {
            return Ok(());
        }
        ensure!(
            actor != self.root_session_id && target != director.session_id,
            "authority is {} at epoch {}; a member cannot control the director or retain the physical host's team-wide authority",
            director.path,
            director.epoch
        );
        ensure!(
            self.store.is_descendant(actor, target).await?,
            "session is not an owned descendant of the caller"
        );
        ensure!(
            !(self.store.is_descendant(actor, director.session_id).await?
                && self
                    .store
                    .is_descendant(director.session_id, target)
                    .await?),
            "physical ancestry does not grant control over the director's subtree"
        );
        ensure!(
            self.director().epoch == director.epoch,
            "director changed during control authorization; retry"
        );
        Ok(())
    }

    pub(crate) fn role_prompt(&self, session_id: Uuid) -> String {
        let director = self.director();
        let role = if director.session_id == session_id {
            "You are the logical director and the user-facing voice. You have team-wide control authority, including siblings and the physical host."
        } else {
            "You are an ordinary team member, not the director. Forward results to the director; do not act as the team's user-facing voice."
        };
        format!(
            "Authoritative team role (epoch {}): director is {} (session:{}). {} This overrides any older director/parent/voice instructions. Physical ownership and paths have not moved; the old host keeps hosting. Goals, plans and context remain per-session and have NOT been transferred or reset. Provider, model, effort, permissions and billing are unchanged. Physical parent edges remain reporting addresses, not authority over the director.",
            director.epoch, director.path, director.session_id, role
        )
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SubagentActivity> {
        self.activity_tx.subscribe()
    }

    pub(crate) fn subscribe_root_messages(&self) -> broadcast::Receiver<TeamInboxMessage> {
        self.root_message_tx.subscribe()
    }

    pub(crate) async fn take_root_inbox(&self) -> Vec<TeamInboxMessage> {
        std::mem::take(&mut *self.root_inbox.lock().await)
    }

    async fn broadcast_root_message(&self, message: TeamInboxMessage) {
        match self.root_message_tx.send(message.clone()) {
            Ok(_) => {
                self.root_message_dispatches
                    .lock()
                    .await
                    .insert(message.message_id, Instant::now());
                self.root_inbox
                    .lock()
                    .await
                    .retain(|queued| queued.message_id != message.message_id);
            }
            Err(error) => {
                self.root_inbox.lock().await.push(error.0);
            }
        }
    }

    pub(crate) fn root_inbox_queued(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.root_inbox_queued)
    }

    /// A root dispatch still inside its retry window: the next sweep confirms
    /// or retries it.
    pub(crate) async fn root_dispatch_pending(&self) -> bool {
        self.root_message_dispatches
            .lock()
            .await
            .values()
            .any(|sent_at| sent_at.elapsed() < ROOT_MESSAGE_RETRY_INTERVAL)
    }

    /// Re-emit durable wake/boundary messages that could not reach the root's
    /// in-memory receiver. Queue/next-turn messages remain dormant until the
    /// root explicitly reaches its next normal boundary.
    pub(crate) async fn wake_pending_root_messages(&self) {
        let messages = {
            let dispatched = self.root_message_dispatches.lock().await;
            let mut inbox = self.root_inbox.lock().await;
            let mut wake = Vec::new();
            let mut retained = Vec::with_capacity(inbox.len());
            for message in inbox.drain(..) {
                if message.delivery == PromptDelivery::Steer
                    && !dispatched.contains_key(&message.message_id)
                {
                    wake.push(message);
                } else {
                    retained.push(message);
                }
            }
            *inbox = retained;
            wake
        };
        for message in messages {
            self.broadcast_root_message(message).await;
        }
    }

    /// Give a child a membership row in the team workspace its binding names.
    ///
    /// `register_child_session` re-homes the child's binding from its own
    /// default workspace onto the owner's, but membership lives in the
    /// workspace projection and does not move with it. A child that is bound
    /// without being a member is shown on the roster and then refused by
    /// `resolve_recipients` as "audience contains a non-member", so every path
    /// that puts a child on the roster has to pass through here.
    async fn join_team_workspace(&self, session_id: Uuid, task_name: &str) -> Result<()> {
        if !self.root_launch.capabilities.multiplayer {
            return Ok(());
        }
        let binding = self
            .store
            .workspace_binding(session_id)
            .await?
            .with_context(|| format!("subagent session {session_id} has no workspace binding"))?;
        let human_display_name = std::env::var("USER").unwrap_or_else(|_| "Local user".to_string());
        let human_participant_id = crate::local_human_participant_id(&human_display_name);
        self.workspace_store()
            .await?
            .ensure_execution_workspace(
                binding.workspace_id,
                self.root_launch
                    .cwd
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("Borg workspace"),
                human_participant_id,
                &human_display_name,
                binding.participant_id,
                task_name,
            )
            .await
    }

    pub(crate) async fn team_message_deliveries(
        &self,
        message_id: Uuid,
    ) -> Result<Vec<crate::RecipientDelivery>> {
        self.workspace_store()
            .await?
            .message_deliveries(message_id)
            .await
    }

    async fn workspace_store(&self) -> Result<&Arc<dyn WorkspaceStore>> {
        self.workspace_store
            .get_or_try_init(|| async {
                self.store.workspace_store().await?.with_context(
                    || "subagent multiplayer requires the canonical workspace projection",
                )
            })
            .await
    }

    /// Reconcile durable workspace deliveries into the director's local
    /// inbox and return any child reports that still need a root transcript
    /// projection. This is deliberately pollable: agent MCP calls may run
    /// outside the director process, where an in-memory broadcast cannot wake
    /// or project into the root session.
    pub(crate) async fn refresh_root_inbox_reports(&self) -> Result<Vec<(Uuid, SubagentActivity)>> {
        let root_session_id = self.table.lock().await.root_session_id;
        let pending = self.pending_messages_for_session(root_session_id).await?;
        let projected = self.projected_root_messages.lock().await.clone();
        let mut reports = Vec::new();
        for message in pending {
            if !projected.contains(&message.message_id)
                && message.sender_session_id != root_session_id
            {
                let sender_name = match self.get(message.sender_session_id).await {
                    Some(agent) => agent.task_name,
                    None => self
                        .workspace_store()
                        .await?
                        .participant(message.sender_session_id)
                        .await?
                        .map(|participant| participant.display_name)
                        .unwrap_or_else(|| message.sender_session_id.to_string()),
                };
                reports.push((
                    message.message_id,
                    SubagentActivity::SessionEvent {
                        parent_session_id: root_session_id,
                        task_name: sender_name,
                        event: SessionEvent::new(
                            message.sender_session_id,
                            0,
                            SessionEventKind::Message {
                                message_id: message.message_id,
                                actor: crate::EventActor::Assistant,
                                text: message.report_text.clone(),
                                attachments: Vec::new(),
                                status: MessageStatus::Complete,
                                delivery: None,
                            },
                        ),
                    },
                ));
            }
            if self
                .store
                .contains_message(root_session_id, message.message_id)
                .await?
            {
                self.root_message_dispatches
                    .lock()
                    .await
                    .remove(&message.message_id);
                self.root_inbox
                    .lock()
                    .await
                    .retain(|queued| queued.message_id != message.message_id);
                if projected.contains(&message.message_id) {
                    self.acknowledge_message_for_session(root_session_id, message.message_id)
                        .await?;
                }
                continue;
            }
            let dispatch_is_recent = self
                .root_message_dispatches
                .lock()
                .await
                .get(&message.message_id)
                .is_some_and(|sent_at| sent_at.elapsed() < ROOT_MESSAGE_RETRY_INTERVAL);
            if dispatch_is_recent {
                continue;
            }
            self.root_message_dispatches
                .lock()
                .await
                .remove(&message.message_id);
            {
                let mut inbox = self.root_inbox.lock().await;
                if !inbox
                    .iter()
                    .any(|queued| queued.message_id == message.message_id)
                {
                    inbox.push(message.clone());
                }
            }
        }
        Ok(reports)
    }

    pub(crate) async fn mark_root_message_projected(&self, message_id: Uuid) {
        self.projected_root_messages.lock().await.insert(message_id);
    }

    pub(crate) async fn root_message_is_projected(&self, message_id: Uuid) -> bool {
        self.projected_root_messages
            .lock()
            .await
            .contains(&message_id)
    }

    // Message persistence keeps sender, recipient, admission, and audience
    // metadata explicit so none can be inferred incorrectly during replay.
    #[allow(clippy::too_many_arguments)]
    /// Capture the sender's images before any routing decision is made.
    ///
    /// Reading happens once, here, in the sender's own process and under its
    /// own authority. Everything after this point travels as digests, so no
    /// recipient is ever asked to open a path this caller chose.
    async fn message_options_with_attachments(
        &self,
        args: &MessageArgs,
    ) -> Result<TeamMessageOptions> {
        let mut options = args.options();
        if !args.attachments.is_empty() {
            options.attachments =
                capture_message_attachments(&self.journal_root, &args.attachments).await?;
        }
        Ok(options)
    }

    // Sender, recipient, actor, body, both delivery axes and the option bag
    // are each independently meaningful here, and the option bag already
    // absorbs the optional ones. Grouping the rest into another struct would
    // only move the argument list behind a name.
    #[allow(clippy::too_many_arguments)]
    async fn persist_team_message(
        &self,
        actor_session_id: Uuid,
        recipient_session_id: Uuid,
        actor: &str,
        message: &str,
        prompt_delivery: PromptDelivery,
        delivery_mode: DeliveryMode,
        options: TeamMessageOptions,
    ) -> Result<(TeamInboxMessage, Option<WorkspaceMessageReceipt>)> {
        // Prove the images before anything durable happens. A message whose
        // bytes cannot be verified must not reach the journal at all, so that
        // no recipient can ever be handed the text with its images silently
        // missing.
        let attachments = options.attachments.clone();
        let attachment_paths =
            resolve_message_attachments(&self.journal_root, &attachments).await?;
        if !self.root_launch.capabilities.multiplayer {
            return Ok((
                TeamInboxMessage {
                    message_id: Uuid::new_v4(),
                    text: attributed_team_message(actor, actor, message, None),
                    report_text: message.to_string(),
                    sender_session_id: actor_session_id,
                    delivery: prompt_delivery,
                    wake: delivery_mode == DeliveryMode::Wake,
                    attachments: attachment_paths,
                },
                None,
            ));
        }
        let actor_binding = self
            .store
            .workspace_binding(actor_session_id)
            .await?
            .with_context(|| format!("team sender session {actor_session_id} has no workspace"))?;
        let recipient_binding = self
            .store
            .workspace_binding(recipient_session_id)
            .await?
            .with_context(|| {
                format!("team recipient session {recipient_session_id} has no workspace")
            })?;
        // The sender's task name ("/root", "/root/worker") only means
        // something inside the sender's own process: every session resolves
        // "/root" to ITSELF. Telling a peer in another process to reply to
        // "/root" therefore addresses the recipient back to itself, which
        // fails as "message recipient must differ from its author" - or, for
        // a peer on a different frontend, is simply not a reachable name.
        // Local subagents share this table, so the task name still works for
        // them; anyone else is given the participant address instead.
        let recipient_is_local_task = {
            let table = self.table.lock().await;
            recipient_session_id == table.root_session_id
                || table.entries.contains_key(&recipient_session_id)
        };
        // Settle whether images may travel BEFORE the workspace below, which
        // is created and given members durably: a refusal afterwards would
        // leave a workspace behind for a message that was never admitted.
        //
        // The test has to be positive evidence: an absent host binding means
        // "nothing recorded a host", not "same host". A session this process
        // drives or a live local owner proves a shared store. Two recorded
        // hosts are either the same host, so the same store, or two enrolled
        // hosts, whose relay uploads the captured bytes for the recipient's
        // host to verify before admission.
        if !attachments.is_empty() {
            // Only a message that really carries images pays for the owner
            // probe, and it is ordered last so the in-memory answers settle it
            // first. A text message touches no new filesystem state at all.
            let images_can_arrive = recipient_is_local_task
                || matches!(
                    (actor_binding.host_id, recipient_binding.host_id),
                    (Some(_), Some(_))
                )
                || crate::local_session_owner_is_active(&self.journal_root, recipient_session_id)
                    .unwrap_or(false);
            ensure!(
                images_can_arrive,
                "images can only be forwarded to a session on this host or to one reached \
                 through an enrolled host relay; send the message without attachments"
            );
        }
        let workspace_store = self.workspace_store().await?;
        let workspace_id = if actor_binding.workspace_id == recipient_binding.workspace_id {
            actor_binding.workspace_id
        } else {
            workspace_store
                .ensure_direct_workspace(
                    actor_binding.participant_id,
                    recipient_binding.participant_id,
                )
                .await?
        };
        let reply_target = if recipient_is_local_task {
            actor.to_string()
        } else {
            format!("participant:{}", actor_binding.participant_id)
        };
        let idempotency_id = Uuid::new_v4();
        let receipt = workspace_store
            .append_message(NewWorkspaceMessage {
                workspace_id,
                author_id: actor_binding.participant_id,
                text: message.to_string(),
                mentions: options.mentions,
                attachments,
                audience: Audience::Direct {
                    participant: recipient_binding.participant_id,
                },
                mode: delivery_mode,
                thread_id: None,
                reply_to_message_id: options.reply_to_message_id,
                idempotency_key: options
                    .idempotency_key
                    .unwrap_or_else(|| format!("team-message:{idempotency_id}")),
            })
            .await?;
        Ok((
            TeamInboxMessage {
                message_id: receipt.message_id,
                text: attributed_team_message(
                    actor,
                    &reply_target,
                    message,
                    Some(receipt.message_id),
                ),
                report_text: message.to_string(),
                sender_session_id: actor_session_id,
                delivery: prompt_delivery,
                wake: delivery_mode == DeliveryMode::Wake,
                attachments: attachment_paths,
            },
            Some(receipt),
        ))
    }

    async fn pending_messages_for_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<TeamInboxMessage>> {
        if !self.root_launch.capabilities.multiplayer {
            return Ok(Vec::new());
        }
        let binding = self
            .store
            .workspace_binding(session_id)
            .await?
            .with_context(|| format!("team session {session_id} has no workspace"))?;
        let workspace_store = self.workspace_store().await?;
        let workspaces = workspace_store
            .list_workspaces_for_participant(binding.participant_id)
            .await?;
        let mut messages = Vec::new();
        for workspace in workspaces {
            let pending = workspace_store
                .pending_message_events(workspace.id, binding.participant_id, 10_000)
                .await?;
            for (event, delivery) in pending {
                let ordering = (event.created_at, event.workspace_id, event.sequence);
                let WorkspaceEventKind::Message { message, .. } = event.kind else {
                    continue;
                };
                messages.push((
                    ordering,
                    self.workspace_inbox_message(message, delivery.mode).await?,
                ));
            }
        }
        messages.sort_by_key(|(ordering, _)| *ordering);
        Ok(messages.into_iter().map(|(_, message)| message).collect())
    }

    async fn workspace_inbox_message(
        &self,
        message: crate::workspace::WorkspaceMessage,
        mode: DeliveryMode,
    ) -> Result<TeamInboxMessage> {
        let (actor, reply_target) = match self.task_name_for_session(message.author_id).await {
            Ok(task_name) => (task_name.clone(), task_name),
            Err(_) => (
                self.workspace_store()
                    .await?
                    .participant(message.author_id)
                    .await?
                    .map(|participant| {
                        format!("{} ({})", participant.display_name, message.author_id)
                    })
                    .unwrap_or_else(|| message.author_id.to_string()),
                format!("participant:{}", message.author_id),
            ),
        };
        // This message is already durable, so a blob lost since it was sent
        // (an unclean shutdown before the store reached disk, say) must cost
        // only that image. Failing here would fail the whole inbox read and,
        // on resume, the session host with it.
        let (attachments, unavailable) =
            resolve_replayed_message_attachments(&self.journal_root, &message.body.attachments)
                .await;
        let body = with_unavailable_image_notes(message.body.text, &unavailable);
        Ok(TeamInboxMessage {
            message_id: message.id,
            text: attributed_team_message(&actor, &reply_target, &body, Some(message.id)),
            report_text: body,
            sender_session_id: message.author_id,
            delivery: match mode {
                DeliveryMode::Boundary | DeliveryMode::Wake => PromptDelivery::Steer,
                DeliveryMode::NextTurn | DeliveryMode::Notify => PromptDelivery::Queue,
            },
            wake: mode == DeliveryMode::Wake,
            attachments,
        })
    }

    pub(crate) async fn unread_messages_for_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<TeamInboxMessage>> {
        self.pending_messages_for_session(session_id).await
    }

    pub async fn acknowledge_message_for_session(
        &self,
        session_id: Uuid,
        message_id: Uuid,
    ) -> Result<()> {
        self.acknowledge_messages_for_session(session_id, &[message_id])
            .await
    }

    /// Acknowledge several team messages, reading the pending set once.
    pub(crate) async fn acknowledge_messages_for_session(
        &self,
        session_id: Uuid,
        message_ids: &[Uuid],
    ) -> Result<()> {
        anyhow::ensure!(
            self.root_launch.capabilities.multiplayer,
            "team acknowledgements require multiplayer capability"
        );
        if message_ids.is_empty() {
            return Ok(());
        }
        let binding = self
            .store
            .workspace_binding(session_id)
            .await?
            .context("team session has no workspace")?;
        let store = self.workspace_store().await?;
        let mut pending_in = HashMap::new();
        for workspace in store
            .list_workspaces_for_participant(binding.participant_id)
            .await?
        {
            for (event, _) in store
                .pending_message_events(workspace.id, binding.participant_id, 10_000)
                .await?
            {
                if let WorkspaceEventKind::Message { message, .. } = &event.kind {
                    pending_in.entry(message.id).or_insert(workspace.id);
                }
            }
        }
        for &message_id in message_ids {
            // The session projection admits a team message as soon as the
            // child journals it complete, so a worker acknowledging work it
            // really did usually finds its delivery already out of the pending
            // set. Resolve the addressed workspace from the delivery itself
            // before deciding the message does not exist: acknowledging twice
            // is ordinary, and reporting "not found" to a worker that followed
            // instructions turns a settled message into a phantom.
            let delivery = store
                .message_deliveries(message_id)
                .await?
                .into_iter()
                .find(|delivery| delivery.recipient_id == binding.participant_id);
            let workspace_id = match (pending_in.get(&message_id), &delivery) {
                (Some(workspace_id), _) => *workspace_id,
                (None, Some(delivery)) => delivery.workspace_id,
                (None, None) => bail!("unread team message not found: {message_id}"),
            };
            // Walk only the edges the store allows. `Admitted` is skipped when
            // the projection already recorded it, and an acknowledged delivery
            // is left exactly as it is rather than being pushed backwards.
            if delivery.is_none_or(|delivery| delivery.state == crate::DeliveryState::Pending) {
                store
                    .transition_message_delivery(
                        workspace_id,
                        message_id,
                        binding.participant_id,
                        crate::DeliveryState::Admitted,
                        None,
                    )
                    .await?;
            }
            store
                .transition_message_delivery(
                    workspace_id,
                    message_id,
                    binding.participant_id,
                    crate::DeliveryState::Acknowledged,
                    None,
                )
                .await?;
        }
        if self.is_root_session(session_id) {
            // Read here, so the idle boundary must not hand them over again.
            self.root_inbox
                .lock()
                .await
                .retain(|message| !message_ids.contains(&message.message_id));
        }
        Ok(())
    }

    /// Display name of a message sender: a child's task name, else the
    /// participant's name.
    async fn sender_label(&self, sender: Uuid) -> String {
        if let Ok(task_name) = self.task_name_for_session(sender).await {
            return task_name;
        }
        let participant = match self.workspace_store().await {
            Ok(store) => store.participant(sender).await.ok().flatten(),
            Err(_) => None,
        };
        participant
            .map(|participant| participant.display_name)
            .unwrap_or_else(|| sender.to_string())
    }

    /// Rebuild the coordinator projection from the durable parent event
    /// stream without starting child actors.
    ///
    /// Parent `SubagentActivity` events remain the topology authority; child
    /// projections only supply each child actor's conversational state.
    pub async fn restore_from_events(
        &self,
        events: &[SessionEvent],
    ) -> Result<Vec<SubagentActivity>> {
        let mut latest = HashMap::<Uuid, SubagentSnapshot>::new();
        let mut projected_root_messages = HashSet::new();
        for event in events {
            if let SessionEventKind::AgentMessageReceived { message_id, .. } = &event.kind {
                projected_root_messages.insert(*message_id);
            }
            if let SessionEventKind::SubagentActivity {
                agent,
                event: child_event,
                ..
            } = &event.kind
            {
                if latest
                    .get(&agent.session_id)
                    .is_none_or(|current| agent.supersedes(current))
                {
                    latest.insert(agent.session_id, agent.clone());
                }
                if let Some(child_event) = child_event
                    && let SessionEventKind::Message {
                        message_id,
                        status: MessageStatus::Complete,
                        ..
                    } = &child_event.kind
                {
                    projected_root_messages.insert(*message_id);
                }
            }
        }
        *self.projected_root_messages.lock().await = projected_root_messages;
        let mut recovery_updates = Vec::new();
        let root_session_id = self.table.lock().await.root_session_id;
        let mut after = None;
        loop {
            let ids = self
                .store
                .descendant_sessions(root_session_id, after, 64)
                .await?;
            let full = ids.len() == 64;
            for id in &ids {
                if latest.contains_key(id) {
                    continue;
                }
                let state = self.store.state(*id).await?;
                let Some(mut agent) = state.subagent_registration else {
                    continue;
                };
                let owner = self.store.session_owner(*id).await?;
                if agent.session_id != *id
                    || agent.parent_session_id == *id
                    || owner != Some(agent.parent_session_id)
                    || (agent.parent_session_id != root_session_id
                        && !self
                            .store
                            .is_descendant(root_session_id, agent.parent_session_id)
                            .await?)
                {
                    tracing::warn!(session_id = %id, "ignored child registration with mismatched durable ownership");
                    continue;
                }
                if latest
                    .values()
                    .any(|current| current.task_name == agent.task_name)
                {
                    // A failed sidecar replacement can be admitted before its
                    // caller restores the previous worker's name. Recover its
                    // identity without stealing that existing routing address.
                    let parent_path = agent
                        .task_name
                        .rsplit_once('/')
                        .map_or("/root", |(parent, _)| parent);
                    agent.task_name = format!("{parent_path}/recovered_{}", id.simple());
                }
                latest.insert(*id, agent);
            }
            if !full {
                break;
            }
            after = ids.last().copied();
        }
        let mut descendants = HashSet::from([root_session_id]);
        loop {
            let before = descendants.len();
            for snapshot in latest.values() {
                if descendants.contains(&snapshot.parent_session_id) {
                    descendants.insert(snapshot.session_id);
                }
            }
            if descendants.len() == before {
                break;
            }
        }
        for mut snapshot in latest.into_values() {
            if !descendants.contains(&snapshot.session_id) {
                continue;
            }
            // An adopted team's running child is its own authority: its actor
            // holds the writer lease and still reports through this team.
            if self
                .table
                .lock()
                .await
                .entries
                .get(&snapshot.session_id)
                .is_some_and(|entry| entry.commands.is_some())
            {
                continue;
            }
            let mirrored = snapshot.clone();
            let mirrored_status = snapshot.status;
            let mut parked_mid_task = snapshot.lifecycle() == SubagentLifecycle::DormantInterrupted;
            let actor_path = child_lock_path(&self.journal_root, snapshot.session_id);
            let mut recovery_failed = false;
            let mut dead_watchers = Vec::new();
            {
                // Configuration is recoverable even when lifecycle is stopped.
                let recovered = async {
                    let _writer = crate::SessionWriterLease::try_acquire(&actor_path)?
                        .with_context(|| {
                            format!("subagent session {} is already active", snapshot.session_id)
                        })?;
                    self.store
                        .register_child_session(snapshot.parent_session_id, snapshot.session_id)
                        .await?;
                    self.store.state(snapshot.session_id).await
                }
                .await;
                match recovered {
                    Ok(state)
                        if state.subagent_registration.is_some() && state.started_at.is_none() =>
                    {
                        project_child_state(&mut snapshot, &state);
                        let detail = if state.status == Some(SessionStatus::Failed) {
                            snapshot.detail.clone()
                        } else {
                            Some("child startup was interrupted before its session started; explicitly retry the worker".into())
                        };
                        snapshot.set_lifecycle(SubagentLifecycle::Failed, detail);
                        parked_mid_task = false;
                        recovery_failed = true;
                    }
                    Ok(state) if state.latest_sequence > 0 => {
                        // No actor runs this child now, so a watcher its journal
                        // still shows running died with the previous one.
                        dead_watchers = state
                            .watches
                            .iter()
                            .filter(|watch| watch.running)
                            .map(|watch| watch.label.clone())
                            .collect();
                        let newer_launch = state
                            .subagent_registration
                            .as_ref()
                            .is_some_and(|registered| registered.supersedes(&snapshot));
                        project_child_state(&mut snapshot, &state);
                        if mirrored_status.is_terminal() && !newer_launch {
                            snapshot.set_lifecycle(mirrored.lifecycle(), mirrored.detail.clone());
                        }
                        // The owner can die without parking its children (a
                        // crash, or its host failing on a store error). A child
                        // whose own journal still ends in flight was cut off
                        // mid-turn, not idle and not stopped: wake it like one
                        // parked mid-task. Anything the child journaled as
                        // stopped or idle keeps that state, so an explicit
                        // stop is never undone here.
                        parked_mid_task |= matches!(
                            snapshot.status,
                            SubagentStatus::Starting
                                | SubagentStatus::Running
                                | SubagentStatus::WaitingForApproval
                        );
                        // A child the parent parked on shutdown journals its own
                        // exit as stopped; the parent's record is the authority.
                        let parked_by_parent = snapshot.status == SubagentStatus::Stopped
                            && mirrored_status == SubagentStatus::Ready;
                        if !snapshot.status.is_terminal() || parked_by_parent {
                            snapshot.set_lifecycle(
                                if parked_mid_task {
                                    SubagentLifecycle::DormantInterrupted
                                } else {
                                    SubagentLifecycle::Dormant
                                },
                                Some(
                                    if parked_mid_task {
                                        PARKED_MID_TASK
                                    } else {
                                        PARKED_WITH_PARENT
                                    }
                                    .into(),
                                ),
                            );
                        }
                    }
                    Ok(_) if mirrored_status.is_terminal() => {}
                    Ok(_) => {
                        snapshot.set_lifecycle(
                            SubagentLifecycle::Failed,
                            Some(
                                "child session had not started before the restart; spawn it again"
                                    .into(),
                            ),
                        );
                        recovery_failed = true;
                    }
                    Err(error) if mirrored_status.is_terminal() => {
                        tracing::warn!(session_id = %snapshot.session_id, %error,
                            "could not refresh stopped child configuration during restore");
                    }
                    Err(error) => {
                        snapshot.set_lifecycle(
                            SubagentLifecycle::Failed,
                            Some(format!("child session cannot be recovered: {error:#}")),
                        );
                        recovery_failed = true;
                    }
                }
                // Restoring the roster is what makes the child addressable
                // again, so it owes the same workspace membership a live start
                // writes. Reported on the snapshot rather than raised: one
                // child that cannot rejoin must not abort recovery of the
                // rest, and a roster entry that silently cannot be messaged is
                // the failure this whole path exists to prevent.
                if !recovery_failed
                    && !snapshot.status.is_terminal()
                    && let Err(error) = self
                        .join_team_workspace(snapshot.session_id, &snapshot.task_name)
                        .await
                {
                    snapshot.detail = Some(format!(
                        "child cannot be messaged until its team membership is repaired: {error:#}"
                    ));
                }
            }
            snapshot.set_lifecycle(snapshot.lifecycle(), snapshot.detail.clone());
            let changed = serde_json::to_value(&snapshot)? != serde_json::to_value(&mirrored)?;
            if changed {
                snapshot.advance(snapshot.source.map(|source| source.child_sequence));
            }
            {
                let mut table = self.table.lock().await;
                table
                    .task_names
                    .insert(snapshot.task_name.clone(), snapshot.session_id);
                table.entries.insert(
                    snapshot.session_id,
                    SubagentEntry {
                        snapshot: snapshot.clone(),
                        commands: None,
                        control: None,
                        inbox: Vec::new(),
                        dormant: !snapshot.status.is_terminal() && !recovery_failed,
                        admitted: true,
                    },
                );
                if (parked_mid_task || !dead_watchers.is_empty())
                    && !recovery_failed
                    && !snapshot.status.is_terminal()
                {
                    let mut message = if parked_mid_task {
                        RESUME_AFTER_RESTART.to_string()
                    } else {
                        String::new()
                    };
                    if !dead_watchers.is_empty() {
                        if !message.is_empty() {
                            message.push(' ');
                        }
                        message.push_str(&format!(
                            "Borg restarted while you had running watchers ({}); they died with the restart and will never report. Check directly what they were watching (rerun or inspect the command), re-arm a watcher only if still needed, and continue your assigned task.",
                            dead_watchers.join(", ")
                        ));
                    }
                    table
                        .resume_after_restore
                        .push((snapshot.session_id, message));
                }
            }
            if changed {
                let update = match snapshot.status {
                    SubagentStatus::Ready => Some(SubagentActivity::Completed {
                        agent: snapshot.clone(),
                    }),
                    SubagentStatus::Stopped => Some(SubagentActivity::Stopped {
                        agent: snapshot.clone(),
                    }),
                    SubagentStatus::Failed => Some(SubagentActivity::Failed {
                        agent: snapshot.clone(),
                    }),
                    SubagentStatus::Starting
                    | SubagentStatus::Running
                    | SubagentStatus::WaitingForApproval => None,
                };
                recovery_updates.extend(update);
            }
        }
        for message in self.pending_messages_for_session(root_session_id).await? {
            if self
                .store
                .contains_message(root_session_id, message.message_id)
                .await?
            {
                self.acknowledge_message_for_session(root_session_id, message.message_id)
                    .await?;
                continue;
            }
            // A restart is not a delivery action. Preserve every pending root
            // message for the next explicit root turn instead of letting an
            // old wake/boundary delivery start work behind an idle TUI.
            self.root_inbox.lock().await.push(message);
        }
        let child_ids = self
            .table
            .lock()
            .await
            .entries
            .values()
            .filter(|entry| !entry.snapshot.status.is_terminal() && entry.commands.is_none())
            .map(|entry| entry.snapshot.session_id)
            .collect::<Vec<_>>();
        for child_id in child_ids {
            let messages = self.pending_messages_for_session(child_id).await?;
            if messages.is_empty() {
                continue;
            }
            let mut fresh_messages = Vec::with_capacity(messages.len());
            for message in messages {
                if self
                    .store
                    .contains_message(child_id, message.message_id)
                    .await?
                {
                    self.acknowledge_message_for_session(child_id, message.message_id)
                        .await?;
                } else {
                    fresh_messages.push(message);
                }
            }
            if fresh_messages.is_empty() {
                continue;
            }
            let mut table = self.table.lock().await;
            let Some(entry) = table.entries.get_mut(&child_id) else {
                continue;
            };
            entry.inbox.extend(fresh_messages);
        }
        let inherited_director = events
            .iter()
            .filter_map(|event| match &event.kind {
                SessionEventKind::TeamDirectorChanged { director } => Some(director.clone()),
                _ => None,
            })
            .next_back();
        if let Some(director) = self
            .store
            .state(self.root_session_id)
            .await?
            .team_director
            .or(inherited_director)
        {
            self.table.lock().await.task_name(director.session_id)?;
            self.apply_director(director);
        }
        // The child ledger is authoritative. The root actor durably records
        // these corrections before it publishes its initial Ready boundary;
        // returning them avoids a best-effort broadcast race during restore.
        Ok(recovery_updates)
    }

    pub async fn spawn(&self, request: SpawnSubagent) -> Result<SubagentSnapshot> {
        let launch = self.subagent_launch(self.root_session_id, &request).await?;
        self.spawn_with_launch(self.root_session_id, &request.task_name, launch)
            .await
    }

    /// Resolve the lane a child runs on: the parent's own, unless the caller
    /// names a different provider, model, or effort.
    ///
    /// The parent's lane is read from its *current* configuration rather than
    /// from the launch this session started with. A session that has switched
    /// provider or model since then would otherwise hand its children the lane
    /// it was launched on, and a fan-out then dies on a route the spawning
    /// parent is not even using, with a refusal it cannot act on.
    async fn subagent_launch(
        &self,
        parent_session_id: Uuid,
        request: &SpawnSubagent,
    ) -> Result<LaunchSession> {
        ensure!(
            !request.desktop || self.is_director(parent_session_id),
            "only the director may grant desktop access"
        );
        let message = required_message(&request.message)?;
        let mut launch = self.root_launch.clone();
        launch.capabilities.desktop = request.desktop;
        if parent_session_id != self.root_session_id {
            let parent = self
                .get(parent_session_id)
                .await
                .context("unknown spawning parent")?;
            launch.cwd = parent.cwd;
            launch.provider = parent.provider;
            launch.model = parent.model;
            launch.effort = parent.effort;
            launch.fast = Some(parent.fast);
            launch.ultrafast = Some(parent.ultrafast);
        }
        launch.request_id = Uuid::new_v4();
        launch.initial_prompt = Some(message);
        // A session that has not recorded a configuration yet, or a store that
        // cannot answer, keeps the launch it was started with.
        let parent = self
            .store
            .state(parent_session_id)
            .await
            .ok()
            .and_then(|state| state.configuration);
        let parent_provider = parent
            .as_ref()
            .map_or(launch.provider, |parent| parent.provider);
        let parent_model = parent
            .as_ref()
            .and_then(|parent| parent.model.clone())
            .or_else(|| launch.model.clone());
        let parent_effort = parent
            .as_ref()
            .and_then(|parent| parent.effort.clone())
            .or_else(|| launch.effort.clone());
        launch.provider = request.provider.unwrap_or(parent_provider);
        validate_subagent_overrides(
            launch.provider,
            request.model.as_deref(),
            request.effort.as_deref(),
        )?;
        // Provider and model are resolved together: a provider without the
        // model that goes with it is not a lane, and every route that runs on
        // Borg's harness refuses a turn that has none. The caller is therefore
        // never asked to know the pair -- naming the provider is enough, and
        // naming neither inherits both from the parent.
        let inherits_parent = launch.provider == parent_provider;
        let inherited_model = inherits_parent.then_some(parent_model.clone()).flatten();
        launch.model = request
            .model
            .clone()
            .or(inherited_model)
            .or_else(|| default_model_for_cross_provider_peer(launch.provider))
            .or_else(|| {
                launch
                    .provider
                    .uses_native_harness()
                    .then(|| launch.provider.model_catalog())
                    .flatten()
                    .map(|catalog| catalog.default_model.to_string())
            });
        // OpenCode resolves/validates its model against the live catalog now,
        // so an unresolvable or retired model fails the spawn, not turn one.
        #[cfg(not(test))]
        if launch.provider == CodingProvider::OpenCode {
            launch.model = Some(
                borg_provider::provider::resolve_opencode_model(launch.model.as_deref())
                    .await
                    .context("resolve OpenCode model for spawn")?,
            );
        }
        ensure_provider_can_spawn(&launch, launch.provider, launch.model.as_deref()).await?;
        if inherits_parent {
            // The parent's live effort is what a worker inherits; the team
            // policy preset still comes first, because it deliberately assigns
            // workers low effort.
            launch.effort = parent_effort;
            launch.effort = effective_worker_effort(&launch, request.effort.clone());
        } else {
            launch.effort = request
                .effort
                .clone()
                .or_else(|| default_effort_for_cross_provider_peer(launch.provider));
        }
        anyhow::ensure!(
            !launch.provider.uses_native_harness() || launch.model.is_some(),
            "{} children run on Borg's harness and need a model: pass model=<id> to \
             spawn_agent, or leave provider and model unset to inherit this session's lane",
            launch.provider.label()
        );
        // Explicit tier overrides are resolved before same-route inheritance.
        if request.fast.is_some() || request.ultrafast.is_some() {
            launch.fast = Some(request.fast.unwrap_or(false));
            launch.ultrafast = Some(request.ultrafast.unwrap_or(false));
        } else if inherits_parent && launch.model == parent_model {
            launch.fast = parent.as_ref().map(|config| config.fast).or(launch.fast);
            launch.ultrafast = parent
                .as_ref()
                .map(|config| config.ultrafast)
                .or(launch.ultrafast);
        } else {
            launch.fast = None;
            launch.ultrafast = None;
        }
        ensure!(
            !(launch.fast.unwrap_or(false) && launch.ultrafast.unwrap_or(false)),
            "choose either fast or ultrafast mode"
        );
        if launch.fast.unwrap_or(false) {
            crate::session::confirmed_speed_support(
                self.executor.as_ref(),
                &launch,
                "fast",
                |support| support.fast,
            )
            .await?;
        }
        if launch.ultrafast.unwrap_or(false) {
            crate::session::confirmed_speed_support(
                self.executor.as_ref(),
                &launch,
                "ultrafast",
                |support| support.ultrafast,
            )
            .await?;
        }
        launch.name = Some(canonical_task_name(&request.task_name)?);
        Ok(launch)
    }

    async fn spawn_with_launch(
        &self,
        parent_session_id: Uuid,
        task_name: &str,
        launch: LaunchSession,
    ) -> Result<SubagentSnapshot> {
        let snapshot = self
            .table
            .lock()
            .await
            .reserve_as(parent_session_id, task_name, &launch)?;
        self.start_reserved(snapshot.clone(), launch, true).await?;
        self.get(snapshot.session_id)
            .await
            .context("started child disappeared")
    }

    /// Spawn a new child without repurposing another task's session.
    async fn assign_task_in_directory_as(
        &self,
        actor_session_id: Uuid,
        request: SpawnSubagent,
        directory: Option<PathBuf>,
    ) -> Result<Value> {
        let mut launch = self.subagent_launch(actor_session_id, &request).await?;
        if let Some(directory) = directory {
            let base = if actor_session_id == self.root_session_id {
                self.root_launch.cwd.clone()
            } else {
                self.get(actor_session_id)
                    .await
                    .context("unknown assignment author")?
                    .cwd
            };
            let directory = base
                .join(directory)
                .canonicalize()
                .context("resolve assigned tool directory")?;
            ensure!(
                directory.is_dir(),
                "assigned tool directory must be an existing directory"
            );
            ensure!(
                launch.permission_mode == crate::PermissionMode::FullAccess
                    || directory.starts_with(base.canonicalize()?),
                "assigning a directory outside the session workspace requires Full Access"
            );
            launch.cwd = directory;
        }
        let parent_path = self.task_name_for_session(actor_session_id).await?;
        launch.name = Some(format!(
            "{parent_path}/{}",
            canonical_task_name(&request.task_name)?
                .strip_prefix("/root/")
                .unwrap()
        ));
        let assignment_name = launch
            .name
            .as_deref()
            .expect("subagent launch has a canonical task name")
            .to_string();
        let member = (actor_session_id != self.root_session_id).then_some(actor_session_id);
        if let Some(member) = member {
            let requester = self
                .get(member)
                .await
                .map_or_else(|| format!("session:{member}"), |agent| agent.task_name);
            let prompt = launch
                .initial_prompt
                .take()
                .expect("subagent launch has an initial prompt");
            launch.initial_prompt = Some(format!(
                "Requested by team member {requester}. Send it your questions and your final \
                 report with send_message to target \"session:{member}\"; the director also \
                 receives your final answer.\n\n{prompt}"
            ));
        }
        let agent = self
            .spawn_with_launch(actor_session_id, &request.task_name, launch)
            .await?;
        let mut value = serde_json::to_value(agent)?;
        value["reused"] = Value::Bool(false);
        value["assignment_task_name"] = Value::String(assignment_name);
        Ok(value)
    }

    /// Return the durable child for a provider-specific sidecar, creating it
    /// without an initial model turn when this is the first request. The task
    /// name is deliberately deterministic so every future `/claude`, `/gpt`,
    /// or `/peer` command resolves to the same child session after hydration.
    pub async fn ensure_sidecar(
        &self,
        task_name: &str,
        provider: CodingProvider,
        model: Option<String>,
        effort: Option<String>,
    ) -> Result<SubagentSnapshot> {
        ensure_provider_can_spawn(&self.root_launch, provider, model.as_deref()).await?;
        let task_name = canonical_task_name(task_name)?;
        let existing = {
            let table = self.table.lock().await;
            table
                .task_names
                .get(&task_name)
                .and_then(|session_id| table.entries.get(session_id))
                .map(|entry| entry.snapshot.clone())
        };
        if let Some(snapshot) = existing {
            anyhow::ensure!(
                snapshot.provider == provider,
                "sidecar {} is pinned to {}, not {}",
                snapshot.task_name,
                snapshot.provider.label(),
                provider.label()
            );
            if let Some(model) = model.as_deref() {
                anyhow::ensure!(
                    snapshot.model.as_deref() == Some(model),
                    "sidecar {} is pinned to model {}, not {}",
                    snapshot.task_name,
                    snapshot.model.as_deref().unwrap_or("<none>"),
                    model
                );
            }
            if let Some(effort) = effort.as_deref() {
                anyhow::ensure!(
                    snapshot.effort.as_deref() == Some(effort),
                    "sidecar {} is pinned to effort {}, not {}",
                    snapshot.task_name,
                    snapshot.effort.as_deref().unwrap_or("<none>"),
                    effort
                );
            }
            if snapshot.status.is_terminal() {
                let mut revived = snapshot.clone();
                revived.transition(
                    SubagentLifecycle::Starting,
                    Some("Waking persistent peer after resume".into()),
                    None,
                );
                let mut launch = self.root_launch.clone();
                launch.capabilities.model_fallback.clear();
                launch.request_id = Uuid::new_v4();
                launch.initial_prompt = None;
                launch.provider = snapshot.provider;
                launch.model = snapshot.model.clone();
                launch.effort = snapshot.effort.clone();
                launch.fast = Some(snapshot.fast);
                launch.ultrafast = Some(snapshot.ultrafast);
                launch.capabilities.desktop = snapshot.desktop;
                launch.cwd = snapshot.cwd.clone();
                launch.name = Some(snapshot.task_name.clone());
                {
                    let mut table = self.table.lock().await;
                    let entry = table
                        .entries
                        .get_mut(&snapshot.session_id)
                        .expect("existing sidecar remains in the coordinator");
                    entry.snapshot = revived.clone();
                    entry.commands = None;
                    entry.control = None;
                    entry.dormant = false;
                }
                if let Err(error) = self.start_reserved(revived, launch, true).await {
                    let mut table = self.table.lock().await;
                    if let Some(entry) = table.entries.get_mut(&snapshot.session_id) {
                        entry.snapshot.transition(
                            SubagentLifecycle::Stopped,
                            Some(format!("Could not wake: {error:#}")),
                            None,
                        );
                        entry.dormant = false;
                        let _ = self
                            .activity_tx
                            .send(snapshot_activity(entry.snapshot.clone()));
                    }
                    return Err(error);
                }
                return Ok(self
                    .get(snapshot.session_id)
                    .await
                    .expect("revived sidecar remains in the coordinator"));
            }
            self.ensure_child_actor(snapshot.session_id).await?;
            return Ok(self
                .get(snapshot.session_id)
                .await
                .expect("ensured sidecar remains in the coordinator"));
        }

        let mut launch = self.root_launch.clone();
        launch.capabilities.model_fallback.clear();
        launch.request_id = Uuid::new_v4();
        launch.initial_prompt = None;
        launch.provider = provider;
        launch.model = model.or_else(|| default_model_for_cross_provider_peer(provider));
        launch.effort = effort.or_else(|| default_effort_for_cross_provider_peer(provider));
        validate_subagent_overrides(
            launch.provider,
            launch.model.as_deref(),
            launch.effort.as_deref(),
        )?;
        anyhow::ensure!(
            !launch.provider.uses_native_harness() || launch.model.is_some(),
            "{} sidecar requires an explicit model",
            provider.label()
        );
        launch.name = Some(task_name.clone());
        let snapshot = self
            .table
            .lock()
            .await
            .reserve(task_name.trim_start_matches("/root/"), &launch)?;
        self.start_reserved(snapshot.clone(), launch, true).await?;
        self.get(snapshot.session_id)
            .await
            .context("started child disappeared")
    }

    /// Replace a deterministic sidecar lane with a fresh child. The previous
    /// child keeps its UUID, journal, usage, and transcript, but is moved to a
    /// unique archived task name so hydration cannot confuse it with the new
    /// `/root/{task_name}` mapping.
    pub async fn rotate_sidecar(
        &self,
        task_name: &str,
        provider: CodingProvider,
        model: Option<String>,
        effort: Option<String>,
    ) -> Result<SubagentSnapshot> {
        let _consultation_guard = self.consultation_lock.lock().await;
        Ok(self
            .rotate_sidecar_locked(task_name, provider, model, effort)
            .await?
            .replacement)
    }

    async fn rotate_sidecar_locked(
        &self,
        task_name: &str,
        provider: CodingProvider,
        model: Option<String>,
        effort: Option<String>,
    ) -> Result<PeerRotation> {
        ensure_provider_can_spawn(&self.root_launch, provider, model.as_deref()).await?;
        let task_name = canonical_sidecar_task_name(task_name)?;
        let launch = self.sidecar_launch(&task_name, provider, model, effort)?;
        let existing = {
            let table = self.table.lock().await;
            table
                .task_names
                .get(&task_name)
                .and_then(|session_id| table.entries.get(session_id))
                .map(|entry| entry.snapshot.clone())
        };
        if let Some(snapshot) = existing.as_ref() {
            anyhow::ensure!(
                snapshot.provider == provider,
                "sidecar {} is pinned to {}, not {}",
                snapshot.task_name,
                snapshot.provider.label(),
                provider.label()
            );
            self.stop_and_wait(snapshot.session_id).await?;
        }

        let archived = if let Some(snapshot) = existing.as_ref() {
            let archived_name = format!("/root/peer_archive_{}", snapshot.session_id.simple());
            let archived = {
                let mut table = self.table.lock().await;
                let entry = table
                    .entries
                    .get_mut(&snapshot.session_id)
                    .expect("sidecar still exists while rotating");
                let mut archived = entry.snapshot.clone();
                archived.task_name = archived_name.clone();
                archived.transition(
                    if archived.lifecycle() == SubagentLifecycle::Failed {
                        SubagentLifecycle::Failed
                    } else {
                        SubagentLifecycle::Stopped
                    },
                    Some(format!("Archived persistent peer; replaced at {task_name}")),
                    None,
                );
                entry.snapshot = archived.clone();
                entry.commands = None;
                entry.control = None;
                entry.dormant = false;
                table.task_names.remove(&task_name);
                table
                    .task_names
                    .insert(archived_name.clone(), snapshot.session_id);
                archived
            };
            Some(archived)
        } else {
            None
        };

        let replacement = {
            let mut table = self.table.lock().await;
            let reserved = table.reserve(
                task_name
                    .strip_prefix("/root/")
                    .expect("canonical sidecar task name"),
                &launch,
            );
            match reserved {
                Ok(replacement) => replacement,
                Err(error) => {
                    table.task_names.remove(&task_name);
                    if let Some(previous) = existing.as_ref() {
                        let previous_id = previous.session_id;
                        let archived_name = format!("/root/peer_archive_{}", previous_id.simple());
                        let mut restored = previous.clone();
                        restored.task_name = task_name.clone();

                        let entry = table
                            .entries
                            .get_mut(&previous_id)
                            .expect("archived sidecar still exists after reservation failure");
                        restored.source = entry.snapshot.source;
                        restored.transition(
                            SubagentLifecycle::Stopped,
                            Some(format!("Peer rotation failed: {error:#}")),
                            None,
                        );
                        entry.snapshot = restored;
                        let _ = self
                            .activity_tx
                            .send(snapshot_activity(entry.snapshot.clone()));
                        entry.commands = None;
                        entry.control = None;
                        entry.dormant = false;
                        table.task_names.remove(&archived_name);
                        table.task_names.insert(task_name.clone(), previous_id);
                    }
                    return Err(error);
                }
            }
        };
        if let Err(error) = self
            .start_reserved(replacement.clone(), launch, false)
            .await
        {
            let mut table = self.table.lock().await;
            table.task_names.remove(&task_name);
            table.entries.remove(&replacement.session_id);
            if let Some(previous) = existing {
                let previous_id = previous.session_id;
                let archived_name = format!("/root/peer_archive_{}", previous_id.simple());
                let mut restored = previous;
                restored.task_name = task_name.clone();

                let entry = table
                    .entries
                    .get_mut(&previous_id)
                    .expect("archived sidecar still exists after replacement failure");
                restored.source = entry.snapshot.source;
                restored.transition(
                    SubagentLifecycle::Stopped,
                    Some(format!("Peer rotation failed: {error:#}")),
                    None,
                );
                entry.snapshot = restored;
                let _ = self
                    .activity_tx
                    .send(snapshot_activity(entry.snapshot.clone()));
                entry.commands = None;
                entry.control = None;
                entry.dormant = false;
                table.task_names.remove(&archived_name);
                table.task_names.insert(task_name, previous_id);
            }
            return Err(error);
        }

        if let Some(archived) = archived.clone() {
            let _ = self
                .activity_tx
                .send(SubagentActivity::Stopped { agent: archived });
        }
        let _ = self.activity_tx.send(SubagentActivity::Started {
            agent: replacement.clone(),
        });
        Ok(PeerRotation {
            archived,
            replacement,
        })
    }

    fn sidecar_launch(
        &self,
        task_name: &str,
        provider: CodingProvider,
        model: Option<String>,
        effort: Option<String>,
    ) -> Result<LaunchSession> {
        let mut launch = self.root_launch.clone();
        launch.capabilities.model_fallback.clear();
        launch.request_id = Uuid::new_v4();
        launch.initial_prompt = None;
        launch.provider = provider;
        launch.model = model.or_else(|| default_model_for_cross_provider_peer(provider));
        launch.effort = effort.or_else(|| default_effort_for_cross_provider_peer(provider));
        validate_subagent_overrides(
            launch.provider,
            launch.model.as_deref(),
            launch.effort.as_deref(),
        )?;
        anyhow::ensure!(
            !launch.provider.uses_native_harness() || launch.model.is_some(),
            "{} sidecar requires an explicit model",
            provider.label()
        );
        launch.name = Some(task_name.to_string());
        Ok(launch)
    }

    async fn stop_and_wait(&self, session_id: Uuid) -> Result<()> {
        let deadline = tokio::time::Instant::now() + SIDECAR_STOP_TIMEOUT;
        let mut stop_sent = false;
        loop {
            let state = {
                let table = self.table.lock().await;
                let entry = table
                    .entries
                    .get(&session_id)
                    .with_context(|| format!("unknown sidecar session {session_id}"))?;
                (
                    entry.commands.clone(),
                    entry.snapshot.status.is_terminal(),
                    entry.dormant,
                    entry.snapshot.task_name.clone(),
                )
            };
            if state.0.is_none() && (state.1 || state.2) {
                return Ok(());
            }
            if let Some(_commands) = state.0
                && !stop_sent
            {
                // The actor can close its receiver before its exit task clears
                // the table entry. Still wait for that cleanup before reuse.
                let _ = self.stop(&session_id.to_string()).await;
                stop_sent = true;
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "{} peer did not stop within {} seconds",
                state.3,
                SIDECAR_STOP_TIMEOUT.as_secs()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Rotate a persistent peer from an agent-facing control. An optional
    /// handoff is queued as the first prompt in the replacement thread after
    /// the archive/new-child boundary is durable.
    pub async fn rotate_peer(
        &self,
        parent_provider: CodingProvider,
        profile: Option<&str>,
        handoff: Option<&str>,
    ) -> Result<Value> {
        let handoff = handoff
            .map(required_message)
            .transpose()?
            .map(|handoff| {
                anyhow::ensure!(
                    handoff.chars().count() <= 200_000,
                    "persistent peer handoff is too long"
                );
                Ok::<_, anyhow::Error>(handoff)
            })
            .transpose()?;
        let _consultation_guard = self.consultation_lock.lock().await;
        let (provider, model, effort) = resolve_persistent_peer_profile(parent_provider, profile)?;
        let (task_name, label) = persistent_peer_lane(provider);
        let rotation = self
            .rotate_sidecar_locked(task_name, provider, model, effort)
            .await?;
        let handoff_queued = if let Some(handoff) = handoff {
            let text = format!(
                "You are taking over the persistent private {label} peer thread. The previous peer was archived and this is a fresh context. Do not invoke another model or ask the human for clarification. Use this handoff as your starting context:\n\n{handoff}"
            );
            self.prompt_child(
                &rotation.replacement.task_name,
                Uuid::new_v4(),
                text,
                Vec::new(),
                PromptDelivery::Queue,
            )
            .await?;
            true
        } else {
            false
        };
        Ok(json!({
            "persistent": true,
            "rotated": true,
            "provider": provider.catalog_backend(),
            "model": rotation.replacement.model,
            "effort": rotation.replacement.effort,
            "thread": rotation.replacement.task_name,
            "archived": rotation.archived,
            "replacement": rotation.replacement,
            "handoff_queued": handoff_queued,
        }))
    }

    /// Ask the persistent provider sidecar for a private second opinion.
    ///
    /// This deliberately reuses the same `/root/claude` or `/root/gpt` child
    /// that the interactive sidecar commands address. The primary model gets
    /// the completed answer synchronously as a tool result; the peer never
    /// receives a tool that can invoke another peer, so consultation cannot
    /// turn into an unbounded model-to-model loop.
    pub async fn consult_peer(
        &self,
        parent_provider: CodingProvider,
        profile: Option<&str>,
        prompt: &str,
    ) -> Result<Value> {
        let prompt = required_message(prompt)?;
        anyhow::ensure!(
            prompt.chars().count() <= 200_000,
            "persistent peer briefing is too long"
        );
        let _consultation_guard = self.consultation_lock.lock().await;
        let (provider, model, effort) = resolve_persistent_peer_profile(parent_provider, profile)?;
        let explicit_profile = profile
            .map(str::trim)
            .is_some_and(|profile| !profile.is_empty());
        let (task_name, label) = persistent_peer_lane(provider);
        let activity = self.subscribe();
        let current = {
            let table = self.table.lock().await;
            let canonical = canonical_sidecar_task_name(task_name)?;
            table
                .task_names
                .get(&canonical)
                .and_then(|session_id| table.entries.get(session_id))
                .map(|entry| entry.snapshot.clone())
        };
        let sidecar = match current {
            Some(current)
                if current.provider != provider
                    || (explicit_profile
                        && (current.model != model || current.effort != effort)) =>
            {
                self.rotate_sidecar_locked(task_name, provider, model.clone(), effort.clone())
                    .await?
                    .replacement
            }
            Some(current) if !explicit_profile => {
                self.ensure_sidecar(
                    task_name,
                    provider,
                    current.model.clone(),
                    current.effort.clone(),
                )
                .await?
            }
            _ => {
                self.ensure_sidecar(task_name, provider, model.clone(), effort.clone())
                    .await?
            }
        };
        let message_id = Uuid::new_v4();
        let peer_prompt = format!(
            "You are the persistent private {label} peer for the primary Borg agent. This is an \
             internal consultation, not a user-facing turn. Do not invoke another model, send \
             team messages, edit files, or ask the human for clarification. You may inspect \
             workspace state when it is necessary to validate the briefing. Return concise, \
             self-contained analysis that the primary agent can use immediately.\n\n{prompt}"
        );
        self.prompt_child(
            &sidecar.task_name,
            message_id,
            peer_prompt,
            Vec::new(),
            // A canceled primary turn must not steer or replace peer work that
            // is still completing. Queueing also gives every consultation a
            // distinct TurnCompleted boundary that can be correlated below.
            PromptDelivery::Queue,
        )
        .await?;

        // The waiter is intentionally detached from the originating MCP call.
        // Provider steering can cancel that call while the peer is still
        // reasoning. In that case the completed result is queued privately at
        // the director's next boundary instead of being orphaned.
        let (result_tx, result_rx) = oneshot::channel();
        let (ack_tx, ack_rx) = oneshot::channel();
        let coordinator = self.clone();
        let background_sidecar = sidecar.clone();
        let background_label = label.to_string();
        tokio::spawn(async move {
            let outcome = coordinator
                .await_peer_consultation(
                    activity,
                    &background_sidecar,
                    message_id,
                    &background_label,
                )
                .await;
            if (result_tx.send(outcome.clone()).is_err() || ack_rx.await.is_err())
                && let Err(error) = coordinator
                    .queue_abandoned_peer_outcome(
                        &background_sidecar,
                        message_id,
                        &background_label,
                        outcome,
                    )
                    .await
            {
                tracing::warn!(
                    %error,
                    consultation_id = %message_id,
                    peer = %background_sidecar.task_name,
                    "could not queue an abandoned peer consultation result"
                );
            }
        });

        let outcome = result_rx
            .await
            .context("persistent peer consultation waiter stopped")?;
        let _ = ack_tx.send(());
        match outcome {
            PeerConsultationOutcome::Completed(response) => Ok(json!({
                "persistent": true,
                "completed": true,
                "consultation_id": message_id,
                "provider": provider.catalog_backend(),
                "model": sidecar.model,
                "effort": sidecar.effort,
                "thread": sidecar.task_name,
                "response": response,
            })),
            PeerConsultationOutcome::Failed(error) => bail!(error),
        }
    }

    async fn await_peer_consultation(
        &self,
        mut activity: broadcast::Receiver<SubagentActivity>,
        sidecar: &SubagentSnapshot,
        message_id: Uuid,
        label: &str,
    ) -> PeerConsultationOutcome {
        let timeout = persistent_peer_consultation_timeout();
        let timeout_label = format_timeout(timeout);
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return PeerConsultationOutcome::Failed(format!(
                    "persistent {label} peer consultation {message_id} timed out after {timeout_label}"
                ));
            }
            match tokio::time::timeout(remaining, activity.recv()).await {
                Ok(Ok(SubagentActivity::SessionEvent { event, .. }))
                    if event.session_id == sidecar.session_id =>
                {
                    match event.kind {
                        SessionEventKind::TurnCompleted {
                            message_id: completed_message_id,
                            final_text,
                            error,
                            ..
                        } if completed_message_id == message_id => {
                            if let Some(error) = error {
                                return PeerConsultationOutcome::Failed(format!(
                                    "persistent {label} peer failed consultation {message_id}: {error}"
                                ));
                            }
                            let response = final_text.trim().to_string();
                            if response.is_empty() {
                                return PeerConsultationOutcome::Failed(format!(
                                    "persistent {label} peer returned an empty response for consultation {message_id}"
                                ));
                            }
                            return PeerConsultationOutcome::Completed(response);
                        }
                        SessionEventKind::StatusChanged {
                            status: SessionStatus::Failed | SessionStatus::Stopped,
                            detail,
                            ..
                        } => {
                            return PeerConsultationOutcome::Failed(format!(
                                "persistent {label} peer stopped before replying{}",
                                detail
                                    .map(|detail| format!(": {detail}"))
                                    .unwrap_or_default()
                            ));
                        }
                        _ => {}
                    }
                }
                Ok(Ok(SubagentActivity::Failed { agent }))
                    if agent.session_id == sidecar.session_id =>
                {
                    return PeerConsultationOutcome::Failed(format!(
                        "persistent {label} peer failed{}",
                        agent
                            .detail
                            .map(|detail| format!(": {detail}"))
                            .unwrap_or_default()
                    ));
                }
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    return PeerConsultationOutcome::Failed(
                        "persistent peer activity stream closed".to_string(),
                    );
                }
                Err(_) => {
                    return PeerConsultationOutcome::Failed(format!(
                        "persistent {label} peer consultation {message_id} timed out after {timeout_label}"
                    ));
                }
            }
        }
    }

    async fn queue_abandoned_peer_outcome(
        &self,
        sidecar: &SubagentSnapshot,
        consultation_id: Uuid,
        label: &str,
        outcome: PeerConsultationOutcome,
    ) -> Result<()> {
        let message = match outcome {
            PeerConsultationOutcome::Completed(response) => format!(
                "Persistent {label} peer consultation {consultation_id} completed after its \
                 original tool call ended. Reconcile this private result before answering the \
                 user.\n\n{response}"
            ),
            PeerConsultationOutcome::Failed(error) => format!(
                "Persistent {label} peer consultation {consultation_id} finished after its \
                 original tool call ended, but did not return a usable result: {error}"
            ),
        };
        let (inbox, _) = self
            .persist_team_message(
                sidecar.session_id,
                self.root_session_id,
                &sidecar.task_name,
                &message,
                PromptDelivery::Queue,
                DeliveryMode::NextTurn,
                TeamMessageOptions::default(),
            )
            .await?;
        self.root_inbox.lock().await.push(inbox);
        Ok(())
    }

    /// Lazily start one metadata-only child after an explicit action targets
    /// it. Concurrent callers either own the wake transition or wait for the
    /// command channel installed by that owner.
    async fn ensure_child_actor(&self, session_id: Uuid) -> Result<mpsc::Sender<HostCommand>> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let wake = {
                let mut table = self.table.lock().await;
                let active = table
                    .entries
                    .values()
                    .filter(|entry| {
                        entry.snapshot.status.consumes_concurrency_slot() && !entry.dormant
                    })
                    .count();
                let max_children = table.max_children();
                let entry = table
                    .entries
                    .get_mut(&session_id)
                    .with_context(|| format!("unknown subagent session {session_id}"))?;
                let terminal = entry.snapshot.status.is_terminal();
                if let Some(commands) = entry.commands.clone() {
                    if !terminal {
                        return Ok(commands);
                    }
                    // A stopping actor still owns its channel; wait for it to
                    // exit before starting a fresh actor on the same session.
                    None
                } else if entry.dormant || terminal {
                    // Stopped and Failed only mean "no live actor and no
                    // automatic resume". An explicit follow-up, wake or prompt
                    // is the owner asking for this worker again, so start it on
                    // its existing session and journal instead of refusing.
                    anyhow::ensure!(
                        active < max_children,
                        "subagent concurrency limit reached ({max_children})"
                    );
                    let previous = entry.snapshot.lifecycle();
                    entry.dormant = false;
                    entry.snapshot.transition(
                        SubagentLifecycle::Starting,
                        Some(if terminal {
                            "Waking stopped subagent after explicit follow-up".to_string()
                        } else {
                            "Waking after parent resume".to_string()
                        }),
                        None,
                    );
                    Some((entry.snapshot.clone(), terminal.then_some(previous)))
                } else {
                    None
                }
            };
            if let Some((snapshot, revived_from)) = wake {
                let mut launch = self.root_launch.clone();
                launch.request_id = Uuid::new_v4();
                launch.initial_prompt = None;
                launch.provider = snapshot.provider;
                launch.model = snapshot.model.clone();
                launch.effort = snapshot.effort.clone();
                launch.fast = Some(snapshot.fast);
                launch.ultrafast = Some(snapshot.ultrafast);
                launch.capabilities.desktop = snapshot.desktop;
                launch.cwd = snapshot.cwd.clone();
                launch.name = Some(snapshot.task_name.clone());
                if let Err(error) = self.start_reserved(snapshot.clone(), launch, false).await {
                    let mut table = self.table.lock().await;
                    if let Some(entry) = table.entries.get_mut(&session_id) {
                        entry.commands = None;
                        entry.control = None;
                        let lifecycle = match revived_from {
                            Some(lifecycle) => {
                                entry.dormant = false;
                                lifecycle
                            }
                            None => {
                                entry.dormant = true;
                                SubagentLifecycle::Dormant
                            }
                        };
                        entry.snapshot.transition(
                            lifecycle,
                            Some(format!("Could not wake: {error:#}")),
                            None,
                        );
                        let _ = self
                            .activity_tx
                            .send(snapshot_activity(entry.snapshot.clone()));
                    }
                    return Err(error);
                }
                let table = self.table.lock().await;
                let entry = table.entries.get(&session_id);
                return match entry.and_then(|entry| entry.commands.clone()) {
                    Some(commands) => Ok(commands),
                    None => Err(anyhow::anyhow!(
                        "subagent {} stopped while starting: {:?} {:?}",
                        entry.map_or("<unknown>", |entry| entry.snapshot.task_name.as_str()),
                        entry.map(|entry| entry.snapshot.status),
                        entry.and_then(|entry| entry.snapshot.detail.clone()),
                    )),
                };
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "subagent actor did not finish starting"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn start_reserved(
        &self,
        snapshot: SubagentSnapshot,
        launch: LaunchSession,
        announce: bool,
    ) -> Result<()> {
        // Detached so a cancelled caller (a steered `runtime_exec`) cannot
        // abandon the start halfway and leave the child `Starting` forever.
        let this = self.clone();
        let session_id = snapshot.session_id;
        tokio::spawn(async move {
            let result = this.start_reserved_now(snapshot, launch, announce).await;
            if let Err(error) = &result {
                let failed = {
                    let mut table = this.table.lock().await;
                    if table
                        .entries
                        .get(&session_id)
                        .is_some_and(|entry| !entry.admitted && entry.commands.is_none())
                    {
                        if let Some(entry) = table.entries.remove(&session_id)
                            && table.task_names.get(&entry.snapshot.task_name) == Some(&session_id)
                        {
                            table.task_names.remove(&entry.snapshot.task_name);
                        }
                        None
                    } else {
                        table
                            .entries
                            .get_mut(&session_id)
                            .filter(|entry| entry.commands.is_none())
                            .map(|entry| {
                                entry.snapshot.transition(
                                    SubagentLifecycle::Failed,
                                    Some(format!("Could not start: {error:#}")),
                                    None,
                                );
                                entry.snapshot.clone()
                            })
                    }
                };
                if let Some(agent) = failed {
                    let _ = this.activity_tx.send(SubagentActivity::Failed { agent });
                }
            }
            result
        })
        .await
        .context("subagent start task failed")?
    }

    async fn start_reserved_now(
        &self,
        snapshot: SubagentSnapshot,
        mut launch: LaunchSession,
        announce: bool,
    ) -> Result<()> {
        let (command_tx, command_rx) = mpsc::channel(64);
        let (control_tx, control_rx) = mpsc::channel(8);
        let interrupt = crate::SessionInterrupt::default();
        let (event_tx, event_rx) = mpsc::channel(256);
        let (repair_tx, repair_rx) = tokio::sync::watch::channel(0);
        let actor_path = child_lock_path(&self.journal_root, snapshot.session_id);
        let actor_session_id = snapshot.session_id;
        let writer = crate::SessionWriterLease::try_acquire(&actor_path)?
            .with_context(|| format!("subagent session {actor_session_id} is already active"))?;
        self.store
            .register_child_session(snapshot.parent_session_id, actor_session_id)
            .await?;
        let preflight = async {
            let state = self.store.state(actor_session_id).await?;
            let registered = self
                .store
                .append(SessionEvent::new(
                    actor_session_id,
                    0,
                    SessionEventKind::SubagentRegistered {
                        agent: snapshot.clone(),
                    },
                ))
                .await?;
            if let Some(entry) = self.table.lock().await.entries.get_mut(&actor_session_id) {
                entry.admitted = true;
            }
            self.publish_child_event(registered).await;
            self.join_team_workspace(actor_session_id, &snapshot.task_name)
                .await?;
            if let Some(capabilities) = state.effective_capabilities {
                launch.capabilities.director_eligible &= capabilities.director_eligible;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = preflight {
            if self
                .table
                .lock()
                .await
                .entries
                .get(&actor_session_id)
                .is_some_and(|entry| entry.admitted)
            {
                // Keep the lease until this failure is durable. Parent publication
                // may be delayed or lost; manifest + child status remain recoverable.
                if let Err(record_error) = self
                    .record_child_failure(actor_session_id, &error, &writer)
                    .await
                {
                    tracing::error!(%actor_session_id, %record_error,
                        "could not record child startup failure; incomplete manifest remains recoverable");
                }
            }
            return Err(error);
        }
        let queued_inbox = {
            let mut table = self.table.lock().await;
            let entry = table
                .entries
                .get_mut(&snapshot.session_id)
                .expect("reserved subagent exists");
            entry.commands = Some(command_tx.clone());
            entry.control = Some((control_tx, interrupt.clone()));
            entry.dormant = false;
            std::mem::take(&mut entry.inbox)
        };
        if announce {
            let _ = self.activity_tx.send(SubagentActivity::Started {
                agent: self
                    .get(actor_session_id)
                    .await
                    .unwrap_or_else(|| snapshot.clone()),
            });
        }
        let actor = tokio::spawn(crate::session::with_live_delivery_repair(
            repair_tx,
            boxed_agent_store_session(
                self.journal_root.clone(),
                actor_session_id,
                launch,
                command_rx,
                control_rx,
                interrupt,
                event_tx,
                Arc::clone(&self.executor),
                Arc::clone(&self.store),
                writer,
                self.clone(),
            ),
        ));
        let coordinator = self.clone();
        let table = self.table.clone();
        let activity_tx = self.activity_tx.clone();
        tokio::spawn(async move {
            coordinator
                .forward_child_events(actor_session_id, event_rx, repair_rx)
                .await;
            if let Err(error) = coordinator
                .replay_child_events(actor_session_id, None)
                .await
            {
                tracing::warn!(%actor_session_id, %error, "could not repair final child journal suffix");
            }
            let outcome = actor
                .await
                .context("subagent actor task failed")
                .and_then(|x| x);
            let store_lost = outcome.as_ref().err().is_some_and(is_store_connection_loss);
            if let Err(error) = &outcome
                && !store_lost
            {
                let recorded = async {
                    let path = child_lock_path(&coordinator.journal_root, actor_session_id);
                    let writer = crate::SessionWriterLease::try_acquire(&path)?
                        .context("child writer still owned after its actor exited")?;
                    coordinator
                        .record_child_failure(actor_session_id, error, &writer)
                        .await
                }
                .await;
                if let Err(record_error) = recorded {
                    tracing::error!(%actor_session_id, %record_error, "could not durably record child actor failure");
                }
            }
            if let Some(activity) = finish_agent(&table, actor_session_id, outcome.err()).await {
                let table = table.lock().await;
                let activity = match (
                    activity,
                    table
                        .entries
                        .get(&actor_session_id)
                        .map(|entry| entry.snapshot.clone()),
                ) {
                    (SubagentActivity::Stopped { .. }, Some(agent)) => {
                        SubagentActivity::Stopped { agent }
                    }
                    (SubagentActivity::Failed { .. }, Some(agent)) => {
                        SubagentActivity::Failed { agent }
                    }
                    (activity, _) => activity,
                };
                let _ = activity_tx.send(activity);
            }
            if store_lost {
                resume_after_store_loss(coordinator, actor_session_id).await;
            }
        });
        for message in queued_inbox {
            command_tx
                .send(HostCommand::TeamPrompt {
                    session_id: actor_session_id,
                    message_id: message.message_id,
                    text: message.text,
                    // A message that waited in the inbox keeps its images. The
                    // wait is the whole reason they could be lost here: the
                    // child was idle when they were sent, so this is where they
                    // are finally handed over.
                    attachments: message.attachments,
                    output_schema: None,
                    delivery: message.delivery,
                    wake: message.wake,
                })
                .await
                .map_err(|_| anyhow::anyhow!("subagent command channel closed while waking"))?;
        }
        Ok(())
    }

    async fn forward_child_events(
        &self,
        session_id: Uuid,
        mut events: mpsc::Receiver<SessionEvent>,
        mut repairs: tokio::sync::watch::Receiver<u64>,
    ) {
        let mut repairs_open = true;
        let mut pending_repair = None;
        let mut retry_at = tokio::time::Instant::now();
        loop {
            let event = tokio::select! {
                event = events.recv() => match event {
                    Some(event) => event,
                    None => break,
                },
                changed = repairs.changed(), if repairs_open => {
                    if changed.is_err() {
                        repairs_open = false;
                        continue;
                    }
                    let through = *repairs.borrow_and_update();
                    pending_repair = Some(pending_repair.unwrap_or(0).max(through));
                    retry_at = tokio::time::Instant::now();
                    continue;
                }
                () = tokio::time::sleep_until(retry_at), if pending_repair.is_some() => {
                    match self.replay_child_events(session_id, pending_repair).await {
                        Ok(()) => pending_repair = None,
                        Err(error) => {
                            tracing::warn!(%session_id, %error, "child delivery repair will retry");
                            retry_at = tokio::time::Instant::now() + Duration::from_secs(1);
                        }
                    }
                    continue;
                }
            };
            let after = self
                .get(session_id)
                .await
                .and_then(|agent| agent.source)
                .map_or(0, |source| source.child_sequence);
            if event.sequence > after.saturating_add(1) {
                // A dropped boundary must be repaired before its successor.
                if let Err(error) = self
                    .replay_child_events(session_id, Some(event.sequence))
                    .await
                {
                    tracing::warn!(%session_id, %error, "child event gap repair will retry");
                    pending_repair = Some(pending_repair.unwrap_or(0).max(event.sequence));
                    retry_at = tokio::time::Instant::now() + Duration::from_secs(1);
                }
            } else {
                self.publish_child_event(event).await;
            }
        }
    }

    async fn record_child_failure(
        &self,
        session_id: Uuid,
        error: &anyhow::Error,
        _writer: &crate::SessionWriterLease,
    ) -> Result<()> {
        let event = self
            .store
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::StatusChanged {
                    status: SessionStatus::Failed,
                    lifecycle: Some(SubagentLifecycle::Failed),
                    detail: Some(format!("{error:#}")),
                },
            ))
            .await?;
        self.publish_child_event(event).await;
        Ok(())
    }

    async fn publish_child_event(&self, event: SessionEvent) {
        let Some(task_name) =
            update_from_session_event(&self.table, event.session_id, &event).await
        else {
            return;
        };
        let Some(agent) = self.get(event.session_id).await else {
            return;
        };
        let _ = self.activity_tx.send(SubagentActivity::SessionEvent {
            parent_session_id: agent.parent_session_id,
            task_name,
            event,
        });
    }

    /// The bounded channel is a latency optimization, not the state authority.
    /// A fixed watermark and bounded pages repair gaps without an unbounded queue.
    async fn replay_child_events(&self, session_id: Uuid, through: Option<u64>) -> Result<()> {
        let through = match through {
            Some(sequence) => sequence,
            None => self.store.state(session_id).await?.latest_sequence,
        };
        loop {
            let Some(agent) = self.get(session_id).await else {
                return Ok(());
            };
            let after = agent.source.map_or(0, |source| source.child_sequence);
            if after >= through {
                return Ok(());
            }
            let events = self.store.events_after(session_id, after, 256).await?;
            ensure!(
                events
                    .first()
                    .is_some_and(|event| event.sequence <= through),
                "child journal suffix missing after {after}"
            );
            for event in events
                .into_iter()
                .take_while(|event| event.sequence <= through)
            {
                self.publish_child_event(event).await;
            }
        }
    }

    pub async fn list(&self, path_prefix: Option<&str>) -> Vec<SubagentSnapshot> {
        let prefix = path_prefix
            .map(str::trim)
            .filter(|prefix| !prefix.is_empty());
        self.table
            .lock()
            .await
            .snapshots()
            .into_iter()
            .filter(|agent| prefix.is_none_or(|prefix| agent.task_name.starts_with(prefix)))
            .collect()
    }

    pub(crate) async fn child_activity_after(
        &self,
        session_id: Uuid,
        after: u64,
        limit: usize,
    ) -> Result<Vec<SubagentActivity>> {
        let Some(agent) = self.get(session_id).await else {
            return Ok(Vec::new());
        };
        Ok(self
            .store
            .events_after(session_id, after, limit)
            .await?
            .into_iter()
            .map(|event| SubagentActivity::SessionEvent {
                parent_session_id: agent.parent_session_id,
                task_name: agent.task_name.clone(),
                event,
            })
            .collect())
    }

    /// Repair canonical worker snapshots and independent child-event delivery
    /// after broadcast lag, including children whose start failed before registration.
    pub(crate) async fn activity_recovery_page(
        &self,
        parent: Uuid,
        after: Option<Uuid>,
        child_sequences: &HashMap<Uuid, u64>,
    ) -> Result<(Vec<SubagentActivity>, Option<Uuid>)> {
        let table = self.table.lock().await;
        let mut descendants = HashSet::from([parent]);
        loop {
            let before = descendants.len();
            for entry in table.entries.values() {
                if descendants.contains(&entry.snapshot.parent_session_id) {
                    descendants.insert(entry.snapshot.session_id);
                }
            }
            if before == descendants.len() {
                break;
            }
        }
        let mut snapshots = table
            .entries
            .values()
            .map(|entry| &entry.snapshot)
            .filter(|agent| {
                agent.session_id != parent
                    && descendants.contains(&agent.session_id)
                    && after.is_none_or(|after| agent.session_id > after)
            })
            .cloned()
            .collect::<Vec<_>>();
        snapshots.sort_by_key(|agent| agent.session_id);
        snapshots.truncate(64);
        let next = (snapshots.len() == 64).then(|| snapshots.last().unwrap().session_id);
        drop(table);
        let mut activity = Vec::new();
        for agent in snapshots {
            // Report/message delivery has its own cursor: the coordinator's
            // state watermark may already be ahead of what this parent received.
            let after = child_sequences.get(&agent.session_id).copied().unwrap_or(0);
            if agent
                .source
                .is_some_and(|source| source.child_sequence > after)
            {
                activity.extend(
                    self.child_activity_after(agent.session_id, after, 16)
                        .await?,
                );
            }
            activity.push(snapshot_activity(agent));
        }
        Ok((activity, next))
    }

    pub async fn get(&self, session_id: Uuid) -> Option<SubagentSnapshot> {
        self.table
            .lock()
            .await
            .entries
            .get(&session_id)
            .map(|entry| entry.snapshot.clone())
    }

    async fn task_name_for_session(&self, session_id: Uuid) -> Result<String> {
        self.table.lock().await.task_name(session_id)
    }

    /// Who `session_id` is on this team, for its system context. Every
    /// top-level session is `/root` of its own tree, so a session could not
    /// otherwise tell its own path from another session's.
    pub(crate) async fn identity_prompt(&self, session_id: Uuid) -> Option<String> {
        let table = self.table.lock().await;
        let path = table.task_name(session_id).ok()?;
        let parent = table
            .entries
            .get(&session_id)
            .map(|entry| entry.snapshot.parent_session_id)
            .filter(|parent| *parent != session_id)
            .and_then(|parent| table.task_name(parent).ok());
        let parent = match parent {
            Some(parent) => format!("Your parent is {parent}."),
            None => "You are the top-level session of this team.".to_string(),
        };
        let delegation =
            format!("Your children are {path}/<name>; list_agents shows the whole director tree.");
        let role = self.role_prompt(session_id);
        Some(format!(
            "{role}\n\nYour identity: team path {path}, session {session_id} (address: \
             participant:{session_id}). {parent} {delegation} \
             Other top-level sessions are /root of their own trees, so a message \
             labelled \"from /root of another session\" is never you."
        ))
    }

    pub async fn resolve_snapshot(&self, target: &str) -> Result<SubagentSnapshot> {
        let table = self.table.lock().await;
        let id = table.resolve(target)?;
        if id == self.root_session_id && !self.is_director(id) {
            drop(table);
            let state = self.store.state(id).await?;
            let now = state.started_at.unwrap_or_else(Utc::now);
            let mut snapshot = SubagentSnapshot {
                session_id: id,
                parent_session_id: id,
                task_name: "/root".into(),
                status: SubagentStatus::Ready,
                lifecycle: Some(SubagentLifecycle::Ready),
                source: None,
                provider: self.root_launch.provider,
                model: self.root_launch.model.clone(),
                effort: self.root_launch.effort.clone(),
                fast: self.root_launch.fast.unwrap_or(false),
                ultrafast: self.root_launch.ultrafast.unwrap_or(false),
                desktop: self.root_launch.capabilities.desktop,
                cwd: self.root_launch.cwd.clone(),
                created_at: now,
                updated_at: now,
                detail: None,
                final_text: None,
                usage: SubagentUsage::default(),
                interrupted_by: None,
            };
            project_child_state(&mut snapshot, &state);
            return Ok(snapshot);
        }
        Ok(table
            .entries
            .get(&id)
            .with_context(|| format!("target {target} is not a child agent"))?
            .snapshot
            .clone())
    }

    /// Send human-authored input directly to a child actor.
    ///
    /// Unlike team messages, this records an ordinary user prompt in the
    /// child's own thread, matching input from a focused TUI composer.
    pub async fn prompt_child(
        &self,
        target: &str,
        message_id: Uuid,
        text: String,
        attachments: Vec<PathBuf>,
        delivery: PromptDelivery,
    ) -> Result<()> {
        anyhow::ensure!(
            !text.trim().is_empty() || !attachments.is_empty(),
            "subagent prompt must not be empty"
        );
        let id = {
            let table = self.table.lock().await;
            let id = table.resolve(target)?;
            anyhow::ensure!(
                id != table.root_session_id,
                "director is not a child session"
            );
            id
        };
        if self
            .store
            .action(id, message_id)
            .await?
            .is_some_and(|action| action.state.is_terminal())
        {
            return Ok(());
        }
        self.ensure_child_actor(id).await?;
        self.store
            .admit_prompt(SessionEvent::new(
                id,
                0,
                SessionEventKind::Message {
                    message_id,
                    actor: EventActor::User,
                    text: text.clone(),
                    attachments: attachments.clone(),
                    status: MessageStatus::Queued,
                    delivery: Some(delivery),
                },
            ))
            .await?;
        let (commands, task_name) = {
            let table = self.table.lock().await;
            let entry = table
                .entries
                .get(&id)
                .ok_or_else(|| anyhow::anyhow!("unknown subagent target: {target}"))?;
            anyhow::ensure!(
                !entry.snapshot.status.is_terminal(),
                "subagent {} is not running",
                entry.snapshot.task_name
            );
            (
                entry.commands.clone().ok_or_else(|| {
                    anyhow::anyhow!("subagent {} is still starting", entry.snapshot.task_name)
                })?,
                entry.snapshot.task_name.clone(),
            )
        };
        commands
            .send(HostCommand::Prompt {
                session_id: id,
                message_id,
                text,
                attachments,
                output_schema: None,
                delivery,
            })
            .await
            .map_err(|_| anyhow::anyhow!("subagent {task_name} command channel closed"))
    }

    pub async fn recall_child_prompt(&self, target: &str, message_id: Option<Uuid>) -> Result<()> {
        let id = {
            let table = self.table.lock().await;
            let id = table.resolve(target)?;
            anyhow::ensure!(
                id != table.root_session_id,
                "director is not a child session"
            );
            id
        };
        self.ensure_child_actor(id).await?;
        let (commands, task_name) = {
            let table = self.table.lock().await;
            let entry = table
                .entries
                .get(&id)
                .ok_or_else(|| anyhow::anyhow!("unknown subagent target: {target}"))?;
            (
                entry.commands.clone().ok_or_else(|| {
                    anyhow::anyhow!("subagent {} is still starting", entry.snapshot.task_name)
                })?,
                entry.snapshot.task_name.clone(),
            )
        };
        commands
            .send(HostCommand::RecallQueuedPrompt {
                session_id: id,
                message_id,
            })
            .await
            .map_err(|_| anyhow::anyhow!("subagent {task_name} command channel closed"))
    }

    /// Steer an active child without waking an idle child.
    pub async fn send_message(&self, target: &str, message: &str) -> Result<()> {
        let root_session_id = self.table.lock().await.root_session_id;
        self.send_message_as(root_session_id, target, message).await
    }

    /// Append one workspace message and immediately fan its single ID out to
    /// locally visible team members. Independent sessions receive the same
    /// durable message from the workspace delivery log.
    pub async fn broadcast_message_as(
        &self,
        actor_session_id: Uuid,
        message: &str,
    ) -> Result<WorkspaceMessageReceipt> {
        self.broadcast_message_as_targeted(
            actor_session_id,
            message,
            TeamBroadcastReach::Workspace,
            PromptDelivery::Steer,
        )
        .await
        .map(|(receipt, _)| receipt)
    }

    /// Append one message addressed to the workers currently doing something.
    ///
    /// This is what `/team` means. A note shouted at the team is for the
    /// agents running right now; it is not a workspace announcement. Addressing
    /// the workspace instead left the message pending for every participant
    /// that ever joined, so a broadcast aimed at the two agents on screen
    /// reported dozens of recipients and buried their copies under traffic
    /// from sessions nobody was watching.
    pub async fn broadcast_message_to_active_as(
        &self,
        actor_session_id: Uuid,
        message: &str,
    ) -> Result<WorkspaceMessageReceipt> {
        self.broadcast_message_as_targeted(
            actor_session_id,
            message,
            TeamBroadcastReach::ActiveTeam,
            PromptDelivery::Steer,
        )
        .await
        .map(|(receipt, _)| receipt)
    }

    /// Also return the team participants eligible when the send began. The
    /// workspace receipt may contain historical members outside this live team.
    pub async fn broadcast_message_as_targeted(
        &self,
        actor_session_id: Uuid,
        message: &str,
        reach: TeamBroadcastReach,
        delivery: PromptDelivery,
    ) -> Result<(WorkspaceMessageReceipt, Vec<Uuid>)> {
        anyhow::ensure!(
            self.root_launch.capabilities.multiplayer,
            "team broadcast requires multiplayer capability"
        );
        let message = required_message(message)?;
        let (actor, recipients) = {
            let table = self.table.lock().await;
            let actor = table.task_name(actor_session_id)?;
            let mut recipients = vec![table.root_session_id];
            recipients.extend(table.entries.iter().filter_map(|(id, entry)| {
                // A worker is on the active team while it holds an
                // execution slot. `Ready` is idle between assignments and a
                // dormant entry is metadata restored from disk: neither is
                // listening, and counting them made a shout at two working
                // agents report a roster nobody could act on.
                let eligible = match reach {
                    TeamBroadcastReach::ActiveTeam => {
                        entry.snapshot.status.consumes_concurrency_slot() && !entry.dormant
                    }
                    TeamBroadcastReach::Workspace => !entry.snapshot.status.is_terminal(),
                };
                eligible.then_some(*id)
            }));
            recipients.sort_unstable();
            recipients.dedup();
            (actor, recipients)
        };
        let sender = self
            .store
            .workspace_binding(actor_session_id)
            .await?
            .context("team sender has no workspace")?;
        let mut target_ids = Vec::new();
        for recipient in &recipients {
            if *recipient != actor_session_id
                && let Some(binding) = self.store.workspace_binding(*recipient).await?
            {
                target_ids.push(binding.participant_id);
            }
        }
        let idempotency_id = Uuid::new_v4();
        let receipt = self
            .workspace_store()
            .await?
            .append_message(NewWorkspaceMessage {
                workspace_id: sender.workspace_id,
                author_id: sender.participant_id,
                text: message.clone(),
                mentions: Vec::new(),
                attachments: Vec::new(),
                audience: match reach {
                    // The live team, now that the recipient set is known.
                    TeamBroadcastReach::ActiveTeam => Audience::Participants {
                        participants: target_ids.clone(),
                    },
                    TeamBroadcastReach::Workspace => Audience::Workspace,
                },
                mode: match delivery {
                    PromptDelivery::Steer => DeliveryMode::Boundary,
                    PromptDelivery::Queue => DeliveryMode::NextTurn,
                },
                thread_id: None,
                reply_to_message_id: None,
                idempotency_key: format!("team-broadcast:{idempotency_id}"),
            })
            .await?;
        let inbox = TeamInboxMessage {
            message_id: receipt.message_id,
            text: attributed_team_message(&actor, &actor, &message, Some(receipt.message_id)),
            report_text: message,
            sender_session_id: actor_session_id,
            delivery,
            wake: false,
            attachments: Vec::new(),
        };
        let root_session_id = self.table.lock().await.root_session_id;
        for recipient in recipients {
            if recipient == actor_session_id {
                continue;
            }
            if recipient == root_session_id {
                self.root_inbox.lock().await.push(inbox.clone());
            } else {
                let mut table = self.table.lock().await;
                if let Some(entry) = table.entries.get_mut(&recipient) {
                    if matches!(
                        entry.snapshot.status,
                        SubagentStatus::Running
                            | SubagentStatus::WaitingForApproval
                            | SubagentStatus::Starting
                    ) {
                        send_prompt(entry, recipient, inbox.clone()).await?;
                    } else {
                        entry.inbox.push(inbox.clone());
                    }
                }
            }
        }
        target_ids.retain(|id| receipt.recipient_ids.contains(id));
        target_ids.sort_unstable();
        target_ids.dedup();
        Ok((receipt, target_ids))
    }

    /// Send a team-attributed message. Child reports addressed to `/root` use
    /// the wake path; sibling and child messages remain next-turn queue work.
    /// Deliver one message to every Borg instance running on this machine.
    ///
    /// This is the reach `/team` deliberately does not have: `/team` addresses
    /// the in-memory team table (this session's subagents plus its root),
    /// while this walks the durable instance registry and routes to each live
    /// local peer independently.
    ///
    /// Scope is local on purpose. Remote directory entries are skipped even
    /// when the relay knows them, because a machine-wide broadcast must not
    /// silently become a cross-account one; that decision stays explicit.
    pub async fn broadcast_local_instances_as(
        &self,
        actor_session_id: Uuid,
        message: &str,
    ) -> Result<BroadcastReach> {
        let message = required_message(message)?;
        let workspace_store = self.workspace_store().await?;
        let mut delivered = Vec::new();
        let mut failed = Vec::new();
        let mut skipped = 0usize;
        let mut reap = Vec::new();
        for instance in workspace_store.list_instances(false).await? {
            let participant_id = instance.participant.id;
            if participant_id == actor_session_id {
                continue;
            }
            // Local means "has a binding in this installation's store". A
            // remote-directory row has no local session to deliver to.
            if self
                .store
                .workspace_binding(participant_id)
                .await?
                .is_none()
            {
                continue;
            }
            let socket_path =
                crate::session_control_socket_path(&self.journal_root, participant_id);
            if !crate::session_control_socket_is_reachable(&socket_path).await {
                // Unreachable peers are counted, not queued: a broadcast that
                // silently piles up in dead inboxes is worse than one that
                // reports its own reach. Rows whose owner is gone for good are
                // tombstoned here as well, so repeated broadcasts converge on
                // the live set instead of re-probing years of dead sessions.
                if !crate::local_control::local_session_owner_is_active_with_pid(
                    &self.journal_root,
                    participant_id,
                    instance.pid,
                )
                .unwrap_or(false)
                {
                    reap.push(participant_id);
                }
                skipped += 1;
                continue;
            }
            match crate::send_local_session_command(
                &socket_path,
                participant_id,
                HostCommand::Prompt {
                    session_id: participant_id,
                    message_id: Uuid::new_v4(),
                    text: message.clone(),
                    attachments: Vec::new(),
                    output_schema: None,
                    delivery: PromptDelivery::Steer,
                },
            )
            .await
            {
                Ok(()) => delivered.push(participant_id),
                Err(error) => {
                    tracing::warn!(%participant_id, %error, "instance broadcast delivery failed");
                    failed.push(participant_id);
                }
            }
        }
        if !reap.is_empty()
            && let Err(error) = workspace_store.mark_local_instances_exited(&reap).await
        {
            tracing::warn!(%error, "could not reap exited local instances during broadcast");
        }
        Ok(BroadcastReach {
            delivered,
            failed,
            skipped_unreachable: skipped,
        })
    }

    pub async fn send_message_as(
        &self,
        actor_session_id: Uuid,
        target: &str,
        message: &str,
    ) -> Result<()> {
        self.send_message_with_options_as(
            actor_session_id,
            target,
            message,
            TeamMessageOptions::default(),
        )
        .await
    }

    pub async fn send_message_with_options_as(
        &self,
        actor_session_id: Uuid,
        target: &str,
        message: &str,
        options: TeamMessageOptions,
    ) -> Result<()> {
        self.route_message_with_options_as(actor_session_id, target, message, options)
            .await
            .map(|_| ())
    }

    /// Refuse a message to a session this machine ran whose owner is gone.
    /// Queueing it reported success for mail nobody will ever read. Only
    /// positive evidence counts: the row was retired, or the owner pid it
    /// recorded here is no longer alive.
    async fn refuse_dead_local_target(&self, actor_session_id: Uuid, target: Uuid) -> Result<()> {
        let socket_path = crate::session_control_socket_path(&self.journal_root, target);
        if crate::session_control_socket_is_reachable(&socket_path).await {
            return Ok(());
        }
        let own_host = self
            .store
            .workspace_binding(actor_session_id)
            .await?
            .and_then(|binding| binding.host_id);
        let Some(instance) = self
            .workspace_store()
            .await?
            .list_instances(true)
            .await?
            .into_iter()
            .find(|instance| instance.participant.id == target)
        else {
            return Ok(());
        };
        let ours = instance.pid.is_some() || (own_host.is_some() && instance.host_id == own_host);
        // Discovery in older owners retired hosted children without control
        // metadata. A positively live supervisor overrides that stale tombstone;
        // admission still goes through the recipient's normal stop/wake policy.
        if ours
            && crate::local_control::local_session_owner_is_active_with_pid(
                &self.journal_root,
                target,
                instance.pid,
            )?
        {
            return Ok(());
        }
        let dead = instance.exited_at.is_some()
            || instance
                .pid
                .and_then(|pid| u32::try_from(pid).ok())
                .is_some_and(|pid| !crate::local_control::process_is_alive(pid));
        ensure!(
            !(ours && dead),
            "session {target} is not running: its process on this machine has exited, so it \
             cannot receive messages. Use list_instances to find a live peer."
        );
        Ok(())
    }

    async fn route_message_with_options_as(
        &self,
        actor_session_id: Uuid,
        target: &str,
        message: &str,
        options: TeamMessageOptions,
    ) -> Result<RoutedTeamMessage> {
        let message = required_message(message)?;
        let delivery = options.delivery.unwrap_or(PromptDelivery::Steer);
        let mode = match delivery {
            PromptDelivery::Steer => DeliveryMode::Boundary,
            PromptDelivery::Queue => DeliveryMode::NextTurn,
        };
        let (actor, local_id, root_session_id) = {
            let table = self.table.lock().await;
            let actor = table.task_name(actor_session_id)?;
            let id = table.resolve(target).ok();
            (actor, id, table.root_session_id)
        };
        let id = match local_id {
            Some(id) => id,
            None => match self.resolve_remote_message_target(target).await? {
                RemoteMessageTarget::Participant(participant_id) => {
                    return self
                        .route_workspace_participant_message_as(
                            actor_session_id,
                            participant_id,
                            &message,
                            options,
                            mode,
                        )
                        .await;
                }
                RemoteMessageTarget::Session(id) => id,
            },
        };
        if local_id.is_none() {
            self.refuse_dead_local_target(actor_session_id, id).await?;
        }
        ensure!(
            id != actor_session_id,
            "message recipient must differ from its author"
        );
        let (inbox_message, receipt) = self
            .persist_team_message(
                actor_session_id,
                id,
                &actor,
                &message,
                delivery,
                mode,
                options,
            )
            .await?;
        let relay_pending = self
            .session_message_needs_relay(actor_session_id, id)
            .await?;
        if local_id.is_none() {
            let dispatched_locally =
                !relay_pending && self.dispatch_session_message(id, inbox_message).await;
            return Ok(RoutedTeamMessage {
                receipt,
                dispatched_locally,
                relay_pending,
                awaiting_wake: false,
            });
        }
        if id == root_session_id {
            self.root_inbox.lock().await.push(inbox_message.clone());
            self.root_inbox_queued.notify_one();
            if actor_session_id != root_session_id {
                let _ = self.activity_tx.send(SubagentActivity::SessionEvent {
                    parent_session_id: root_session_id,
                    task_name: actor,
                    event: SessionEvent::new(
                        actor_session_id,
                        0,
                        SessionEventKind::Message {
                            message_id: inbox_message.message_id,
                            actor: crate::EventActor::Assistant,
                            text: message,
                            attachments: Vec::new(),
                            status: MessageStatus::Complete,
                            delivery: None,
                        },
                    ),
                });
            }
            return Ok(RoutedTeamMessage {
                receipt,
                dispatched_locally: true,
                relay_pending,
                awaiting_wake: false,
            });
        }
        let mut table = self.table.lock().await;
        let entry = table
            .entries
            .get_mut(&id)
            .expect("resolved subagent exists");
        let awaiting_wake = if matches!(
            entry.snapshot.status,
            SubagentStatus::Running | SubagentStatus::WaitingForApproval | SubagentStatus::Starting
        ) && entry.commands.is_some()
        {
            send_prompt(entry, id, inbox_message).await?;
            false
        } else {
            entry.inbox.push(inbox_message);
            true
        };
        Ok(RoutedTeamMessage {
            receipt,
            dispatched_locally: true,
            relay_pending,
            awaiting_wake,
        })
    }

    /// Wake an idle child, or steer a running provider when supported.
    pub async fn followup_task(&self, target: &str, message: &str) -> Result<()> {
        let root_session_id = self.table.lock().await.root_session_id;
        self.followup_task_as(root_session_id, target, message)
            .await
    }

    /// Wake or steer a team recipient while preserving the sender identity.
    pub async fn followup_task_as(
        &self,
        actor_session_id: Uuid,
        target: &str,
        message: &str,
    ) -> Result<()> {
        self.followup_task_with_options_as(
            actor_session_id,
            target,
            message,
            TeamMessageOptions::default(),
        )
        .await
    }

    pub async fn followup_task_with_options_as(
        &self,
        actor_session_id: Uuid,
        target: &str,
        message: &str,
        options: TeamMessageOptions,
    ) -> Result<()> {
        self.route_followup_task_with_options_as(actor_session_id, target, message, options)
            .await
            .map(|_| ())
    }

    /// Whether `session_id` has a followup_task still unanswered.
    pub(crate) fn is_awaiting_reply(&self, session_id: Uuid) -> bool {
        self.awaiting_reply
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&session_id)
            .is_some_and(|replies| replies.outstanding > 0)
    }

    /// Counts team message `message_id` reaching `session_id` as the answer to
    /// one of its unanswered followup_tasks. True when it is one, also when it
    /// was already counted (the wait and the prompt both see a message).
    pub(crate) fn take_awaiting_reply(&self, session_id: Uuid, message_id: Uuid) -> bool {
        let mut awaiting = self
            .awaiting_reply
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(replies) = awaiting.get_mut(&session_id) else {
            return false;
        };
        if replies.answered.contains(&message_id) {
            return true;
        }
        if replies.outstanding == 0 {
            return false;
        }
        replies.outstanding -= 1;
        if replies.answered.len() == AWAITING_REPLY_MEMORY {
            replies.answered.pop_front();
        }
        replies.answered.push_back(message_id);
        true
    }

    async fn route_followup_task_with_options_as(
        &self,
        actor_session_id: Uuid,
        target: &str,
        message: &str,
        options: TeamMessageOptions,
    ) -> Result<RoutedTeamMessage> {
        let message = required_message(message)?;
        self.awaiting_reply
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(actor_session_id)
            .or_default()
            .outstanding += 1;
        let (actor, local_id, root_session_id, status) = {
            let table = self.table.lock().await;
            let actor = table.task_name(actor_session_id)?;
            let id = table.resolve(target).ok();
            let status =
                id.and_then(|id| table.entries.get(&id).map(|entry| entry.snapshot.status));
            (actor, id, table.root_session_id, status)
        };
        let id = match local_id {
            Some(id) => id,
            None => match self.resolve_remote_message_target(target).await? {
                RemoteMessageTarget::Participant(participant_id) => {
                    return self
                        .route_workspace_participant_message_as(
                            actor_session_id,
                            participant_id,
                            &message,
                            options,
                            DeliveryMode::Wake,
                        )
                        .await;
                }
                RemoteMessageTarget::Session(id) => id,
            },
        };
        if local_id.is_none() {
            self.refuse_dead_local_target(actor_session_id, id).await?;
        }
        ensure!(
            id != actor_session_id,
            "message recipient must differ from its author"
        );
        let (inbox_message, receipt) = self
            .persist_team_message(
                actor_session_id,
                id,
                &actor,
                &message,
                PromptDelivery::Steer,
                if local_id.is_none()
                    || status.is_some_and(|status| {
                        status == SubagentStatus::Ready || status.is_terminal()
                    })
                {
                    DeliveryMode::Wake
                } else {
                    DeliveryMode::Boundary
                },
                options,
            )
            .await?;
        let relay_pending = self
            .session_message_needs_relay(actor_session_id, id)
            .await?;
        if local_id.is_none() {
            let dispatched_locally =
                !relay_pending && self.dispatch_session_message(id, inbox_message).await;
            return Ok(RoutedTeamMessage {
                receipt,
                dispatched_locally,
                relay_pending,
                awaiting_wake: false,
            });
        }
        if id == root_session_id {
            let mut messages = self.take_root_inbox().await;
            messages.push(inbox_message);
            for message in messages {
                self.broadcast_root_message(message).await;
            }
            return Ok(RoutedTeamMessage {
                receipt,
                dispatched_locally: true,
                relay_pending,
                awaiting_wake: false,
            });
        }
        self.ensure_child_actor(id).await?;
        let mut table = self.table.lock().await;
        let entry = table
            .entries
            .get_mut(&id)
            .expect("resolved subagent exists");
        if entry.snapshot.status.is_terminal() {
            bail!("subagent {} is not running", entry.snapshot.task_name);
        }
        let mut messages = std::mem::take(&mut entry.inbox);
        messages.push(inbox_message);
        self.mark_seen(actor_session_id, &entry.snapshot).await;
        for message in messages {
            send_prompt(entry, id, message).await?;
        }
        Ok(RoutedTeamMessage {
            receipt,
            dispatched_locally: true,
            relay_pending,
            awaiting_wake: false,
        })
    }

    async fn dispatch_session_message(&self, session_id: Uuid, message: TeamInboxMessage) -> bool {
        // Persistence already succeeded. A failed best-effort handoff must
        // not hide the receipt and invite a second message with a new ID.
        let result: Result<()> = async {
            let owner = self
                .store
                .owning_root_session(session_id)
                .await?
                .unwrap_or(session_id);
            let socket = crate::session_control_socket_path(&self.journal_root, owner);
            crate::send_local_session_command(
                &socket,
                session_id,
                HostCommand::TeamPrompt {
                    session_id,
                    message_id: message.message_id,
                    text: message.text,
                    attachments: message.attachments,
                    output_schema: None,
                    delivery: message.delivery,
                    wake: message.wake,
                },
            )
            .await
        }
        .await;
        if let Err(error) = result {
            tracing::debug!(%error, %session_id, "durable message awaits its manager");
            return false;
        }
        true
    }

    /// A cross-process handoff names only a durable message. The receiving
    /// manager, not the sender's wire payload, supplies its content and mode.
    pub(crate) async fn deliver_child_message(&self, child: Uuid, message_id: Uuid) -> Result<()> {
        ensure!(
            self.table.lock().await.entries.contains_key(&child),
            "unknown owned child"
        );
        ensure!(
            self.store.owning_root_session(child).await? == Some(self.root_session_id),
            "message targets a child of a different manager"
        );
        let binding = self
            .store
            .workspace_binding(child)
            .await?
            .context("child has no workspace binding")?;
        let workspace = self.workspace_store().await?;
        let delivery = workspace
            .message_deliveries(message_id)
            .await?
            .into_iter()
            .find(|delivery| delivery.recipient_id == binding.participant_id)
            .context("message is not addressed to this child")?;
        if matches!(
            delivery.state,
            crate::DeliveryState::Acknowledged
                | crate::DeliveryState::Recalled
                | crate::DeliveryState::Failed
        ) || self.store.contains_message(child, message_id).await?
        {
            return Ok(());
        }
        let event = workspace
            .replay(
                delivery.workspace_id,
                binding.participant_id,
                delivery.sequence.saturating_sub(1),
                1,
            )
            .await?
            .into_iter()
            .next()
            .context("missing durable child message")?;
        let WorkspaceEventKind::Message { message, .. } = event.kind else {
            bail!("child delivery does not reference a message");
        };
        ensure!(
            message.id == message_id,
            "child delivery references a different message"
        );
        let inbox_message = self.workspace_inbox_message(message, delivery.mode).await?;
        let wake = delivery.mode == DeliveryMode::Wake;
        {
            let mut table = self.table.lock().await;
            let entry = table
                .entries
                .get_mut(&child)
                .context("unknown owned child")?;
            if !entry
                .inbox
                .iter()
                .any(|queued| queued.message_id == message_id)
            {
                entry.inbox.push(inbox_message);
            }
            // A peer message is not permission to restart a stopped worker.
            if entry.snapshot.status.is_terminal()
                || (!wake
                    && !matches!(
                        entry.snapshot.status,
                        SubagentStatus::Running
                            | SubagentStatus::WaitingForApproval
                            | SubagentStatus::Starting
                    ))
            {
                return Ok(());
            }
        }
        // Queue first so an unavailable actor or exhausted concurrency leaves
        // the original message ready for a later handoff, without a new ID.
        if wake {
            self.ensure_child_actor(child).await?;
        }
        let mut table = self.table.lock().await;
        let entry = table
            .entries
            .get_mut(&child)
            .context("unknown owned child")?;
        if entry.commands.is_some() {
            let mut messages = std::mem::take(&mut entry.inbox).into_iter();
            while let Some(message) = messages.next() {
                if let Err(error) = send_prompt(entry, child, message).await {
                    entry.inbox.extend(messages);
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    async fn session_message_needs_relay(&self, sender: Uuid, recipient: Uuid) -> Result<bool> {
        let sender_host = self
            .store
            .workspace_binding(sender)
            .await?
            .and_then(|binding| binding.host_id);
        let recipient_host = self
            .store
            .workspace_binding(recipient)
            .await?
            .and_then(|binding| binding.host_id);
        Ok(sender_host.is_some() && recipient_host.is_some() && sender_host != recipient_host)
    }

    /// Resolve a non-local message target. A `session:`/bare UUID (or the
    /// `name (UUID)` label used in attributed team messages) routes as a
    /// session when a local workspace binding exists and otherwise falls
    /// back to the discovered participant with that id.
    async fn resolve_remote_message_target(&self, target: &str) -> Result<RemoteMessageTarget> {
        let (id, explicit_participant) = parse_remote_message_target(target)?;
        if explicit_participant {
            return Ok(RemoteMessageTarget::Participant(id));
        }
        if self.store.workspace_binding(id).await?.is_some() {
            return Ok(RemoteMessageTarget::Session(id));
        }
        if self
            .workspace_store()
            .await?
            .participant(id)
            .await?
            .is_some()
        {
            return Ok(RemoteMessageTarget::Participant(id));
        }
        bail!(
            "unknown message target {id}: no local session or discovered participant has that \
             id; run list_instances and use participant:<id>"
        )
    }

    async fn with_sender_address(&self, actor_session_id: Uuid, mut value: Value) -> Result<Value> {
        if let Some(binding) = self.store.workspace_binding(actor_session_id).await? {
            value["sender"] = json!(format!("participant:{}", binding.participant_id));
        }
        Ok(value)
    }

    async fn route_workspace_participant_message_as(
        &self,
        actor_session_id: Uuid,
        recipient_participant_id: Uuid,
        message: &str,
        options: TeamMessageOptions,
        mode: DeliveryMode,
    ) -> Result<RoutedTeamMessage> {
        let actor = self
            .store
            .workspace_binding(actor_session_id)
            .await?
            .context("message sender has no workspace")?;
        ensure!(
            actor.participant_id != recipient_participant_id,
            "message recipient must differ from its author"
        );
        self.refuse_dead_local_target(actor_session_id, recipient_participant_id)
            .await?;
        let store = self.workspace_store().await?;
        if self
            .store
            .workspace_binding(recipient_participant_id)
            .await?
            .is_some()
        {
            return match mode {
                DeliveryMode::Wake => {
                    Box::pin(self.route_followup_task_with_options_as(
                        actor_session_id,
                        &format!("session:{recipient_participant_id}"),
                        message,
                        options,
                    ))
                    .await
                }
                _ => {
                    Box::pin(self.route_message_with_options_as(
                        actor_session_id,
                        &format!("session:{recipient_participant_id}"),
                        message,
                        options,
                    ))
                    .await
                }
            };
        }
        // Past the local redirect, so this participant has no session in this
        // installation: only this host's relay can carry its images, by
        // uploading the captured bytes for the recipient's host to verify.
        // Refuse before ensure_direct_workspace and the append below, both
        // durable, rather than admit a message whose images cannot arrive.
        ensure!(
            options.attachments.is_empty() || actor.host_id.is_some(),
            "images can only reach a participant on another machine through an enrolled host \
             relay, and this session is not enrolled; send without attachments"
        );
        resolve_message_attachments(&self.journal_root, &options.attachments).await?;
        let roster = store
            .workspace_roster(actor.workspace_id, actor.participant_id)
            .await?;
        let workspace_id = if roster
            .iter()
            .any(|entry| entry.participant.id == recipient_participant_id)
        {
            actor.workspace_id
        } else {
            store
                .ensure_direct_workspace(actor.participant_id, recipient_participant_id)
                .await?
        };
        let idempotency_id = Uuid::new_v4();
        let receipt = store
            .append_message(NewWorkspaceMessage {
                workspace_id,
                author_id: actor.participant_id,
                text: message.to_string(),
                mentions: options.mentions,
                attachments: options.attachments,
                audience: Audience::Direct {
                    participant: recipient_participant_id,
                },
                mode,
                thread_id: None,
                reply_to_message_id: options.reply_to_message_id,
                idempotency_key: format!("participant-message:{idempotency_id}"),
            })
            .await?;
        Ok(RoutedTeamMessage {
            receipt: Some(receipt),
            dispatched_locally: false,
            relay_pending: actor.host_id.is_some(),
            awaiting_wake: false,
        })
    }

    /// Apply the same live session commands as /model and /effort. Wait for
    /// the child's durable configuration event before returning its snapshot;
    /// accepting a command into its channel is not proof the switch worked.
    pub async fn configure_child(
        &self,
        target: &str,
        provider: Option<CodingProvider>,
        model: Option<String>,
        effort: Option<String>,
        fast: Option<bool>,
        ultrafast: Option<bool>,
    ) -> Result<SubagentSnapshot> {
        ensure!(
            self.table.lock().await.resolve(target)? != self.root_session_id,
            "target {target} is not a child agent; configure the physical host directly"
        );
        self.resolve_snapshot(target).await?;
        let value = self
            .configure_agent_as(
                self.director().session_id,
                target,
                provider,
                model,
                effort,
                fast,
                ultrafast,
            )
            .await?;
        serde_json::from_value(value).context("target is not a child agent")
    }

    pub(crate) fn configuration_applied(
        &self,
        session_id: Uuid,
        request_id: Uuid,
        result: std::result::Result<(), String>,
    ) {
        let _ = self.configuration_tx.send((session_id, request_id, result));
    }

    #[allow(clippy::too_many_arguments)]
    async fn configure_agent_as(
        &self,
        actor_session_id: Uuid,
        target: &str,
        provider: Option<CodingProvider>,
        model: Option<String>,
        effort: Option<String>,
        fast: Option<bool>,
        ultrafast: Option<bool>,
    ) -> Result<Value> {
        ensure!(
            provider.is_some()
                || model.is_some()
                || effort.is_some()
                || fast.is_some()
                || ultrafast.is_some(),
            "specify at least one of provider, model, effort, fast, or ultrafast"
        );
        ensure!(
            !(fast == Some(true) && ultrafast == Some(true)),
            "choose either fast or ultrafast mode"
        );
        let _guard = self.configure_lock.lock().await;
        let session_id = {
            let table = self.table.lock().await;
            let id = if target.trim() == "self" {
                actor_session_id
            } else {
                table.resolve(target)?
            };
            ensure!(
                id == actor_session_id || self.is_director(actor_session_id),
                "only the director may configure another agent"
            );
            table.task_name(id)?;
            id
        };
        let current = self
            .store
            .state(session_id)
            .await?
            .configuration
            .context("session has no recorded configuration")?;
        let selected = provider.unwrap_or(current.provider);
        let model = model.map(|model| model.trim().to_string());
        ensure!(
            model.as_deref().is_none_or(|model| !model.is_empty()),
            "model cannot be empty"
        );
        let effort = effort.map(|effort| effort.trim().to_ascii_lowercase());
        ensure!(
            effort.as_deref().is_none_or(|effort| !effort.is_empty()),
            "effort cannot be empty"
        );
        if let Some(effort) = effort.as_deref() {
            ensure!(
                matches!(
                    effort,
                    "none" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
                ),
                "effort must be one of none, low, medium, high, xhigh, max, or ultra"
            );
        }
        validate_subagent_overrides(selected, model.as_deref(), effort.as_deref())?;
        let expected_model = if selected != current.provider {
            model.clone().or_else(|| {
                selected
                    .model_catalog()
                    .map(|catalog| catalog.default_model.to_string())
            })
        } else {
            model.clone().or_else(|| current.model.clone())
        };
        if selected != current.provider {
            ensure_provider_can_spawn(&self.root_launch, selected, expected_model.as_deref())
                .await?;
        }
        ensure!(
            !selected.uses_native_harness() || expected_model.is_some(),
            "{} requires a model; pass model=<id>",
            selected.label()
        );
        // Reconfigure a dormant child durably without starting it or releasing its stop.
        let dormant = {
            let table = self.table.lock().await;
            table
                .entries
                .get(&session_id)
                .is_some_and(|entry| entry.dormant || entry.snapshot.status.is_terminal())
        };
        if dormant {
            // A terminal status can precede actor cleanup. Do not write its
            // journal from here until the old writer has relinquished it.
            self.stop_and_wait(session_id).await?;
            let mut launch = self.root_launch.clone();
            launch.cwd = current.cwd.clone();
            launch.provider = current.provider;
            launch.model = current.model.clone();
            launch.effort = current.effort.clone();
            launch.fast = Some(current.fast);
            launch.ultrafast = Some(current.ultrafast);
            launch.permission_mode = current.permission_mode;
            launch.response_language = current.response_language;
            let mut journal = crate::session::RuntimeSessionStore::new(
                Arc::clone(&self.store),
                Vec::new(),
                false,
            );
            let (events, _receiver) = mpsc::channel(16);
            crate::session::apply_session_config(
                &mut journal,
                &events,
                session_id,
                &mut launch,
                self.executor.as_ref(),
                crate::SessionConfigAction::SetAgent {
                    request_id: Uuid::new_v4(),
                    provider,
                    model,
                    effort,
                    fast,
                    ultrafast,
                },
            )
            .await?;
            let state = self.store.state(session_id).await?;
            let config = state
                .configuration
                .context("configured session has no configuration")?;
            let mut table = self.table.lock().await;
            let entry = table
                .entries
                .get_mut(&session_id)
                .context("not a managed agent")?;
            entry.snapshot.provider = config.provider;
            entry.snapshot.model = config.model;
            entry.snapshot.effort = config.effort;
            entry.snapshot.fast = config.fast;
            entry.snapshot.ultrafast = config.ultrafast;
            entry.snapshot.advance(Some(state.latest_sequence));
            if let Some(activity_at) = state.activity_at {
                entry.snapshot.updated_at = entry.snapshot.updated_at.max(activity_at);
            }
            let agent = entry.snapshot.clone();
            drop(table);
            let _ = self.activity_tx.send(snapshot_activity(agent.clone()));
            return Ok(serde_json::to_value(agent)?);
        }
        // Configuration never starts a parked actor.
        let sender = if session_id == self.root_session_id {
            self.root_commands
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        } else {
            let table = self.table.lock().await;
            let entry = table
                .entries
                .get(&session_id)
                .context("not a managed agent")?;
            ensure!(
                !entry.dormant && !entry.snapshot.status.is_terminal(),
                "child is paused or stopped; configuration does not resume it"
            );
            Some(
                entry
                    .commands
                    .clone()
                    .context("child has no live control channel")?,
            )
        };
        let mut confirmations = self.configuration_tx.subscribe();
        let request_id = Uuid::new_v4();
        let command = HostCommand::Configure {
            session_id,
            action: crate::SessionConfigAction::SetAgent {
                request_id,
                provider,
                model,
                effort,
                fast,
                ultrafast,
            },
        };
        if let Some(sender) = sender {
            sender
                .send(command)
                .await
                .context("agent command channel closed")?;
        } else {
            let socket = crate::session_control_socket_path(&self.journal_root, session_id);
            crate::send_local_session_command(&socket, session_id, command).await?;
        }
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match confirmations.recv().await {
                    Ok((id, request, result)) if id == session_id && request == request_id => {
                        return result.map_err(anyhow::Error::msg);
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        bail!("configuration confirmation channel closed")
                    }
                }
            }
        })
        .await
        .context("agent did not confirm its configuration within 30 seconds")??;
        let state = self.store.state(session_id).await?;
        if self.get(session_id).await.is_some() {
            self.replay_child_events(session_id, Some(state.latest_sequence))
                .await?;
            let agent = self
                .get(session_id)
                .await
                .context("configured child disappeared")?;
            let _ = self.activity_tx.send(snapshot_activity(agent.clone()));
            return Ok(serde_json::to_value(agent)?);
        }
        let config = state
            .configuration
            .context("configured session has no configuration")?;
        let mut value = serde_json::to_value(config)?;
        value["session_id"] = json!(session_id);
        value["task_name"] = json!(self.table.lock().await.task_name(session_id)?);
        Ok(value)
    }

    pub(crate) async fn background_action(&self, target: Uuid, tool_call_id: String) {
        let sender = self
            .table
            .lock()
            .await
            .entries
            .get(&target)
            .and_then(|entry| entry.commands.clone());
        if let Some(sender) = sender
            && let Err(error) = sender.try_send(HostCommand::BackgroundAction {
                session_id: target,
                target: None,
                tool_call_id,
            })
        {
            tracing::warn!(%target, %error, "could not background child action");
        }
    }

    /// Interrupt the current turn through the UI path.
    pub async fn interrupt(&self, target: &str) -> Result<()> {
        self.set_interrupter(target, None).await;
        self.send_command(target, |session_id| HostCommand::Interrupt { session_id })
            .await
    }

    async fn set_interrupter(&self, target: &str, interrupter: Option<Uuid>) {
        let mut table = self.table.lock().await;
        if let Ok(id) = table.resolve(target)
            && let Some(entry) = table.entries.get_mut(&id)
        {
            entry.snapshot.interrupted_by = interrupter;
            entry.snapshot.advance(None);
        }
    }

    pub async fn flush_pending_input(&self, target: &str) -> Result<()> {
        self.send_command(target, |session_id| HostCommand::FlushPendingInput {
            session_id,
        })
        .await
    }

    pub async fn stop(&self, target: &str) -> Result<()> {
        // A stopped child may be revived by an explicit follow-up; that must
        // not be announced as a parent lifting its own interrupt.
        self.set_interrupter(target, None).await;
        self.send_command(target, |session_id| HostCommand::Stop { session_id })
            .await
    }

    /// Stop every currently live child when the owning root session stops.
    /// Dormant metadata-only children have no process or command channel and
    /// therefore require no work here.
    /// Stop every live child because the root is shutting down (quit, exit or
    /// an ownership handoff). Children are parked, not stopped: a restart
    /// restores them, and one that was mid-task is woken to continue.
    pub(crate) async fn stop_all(&self) -> Vec<SubagentActivity> {
        let children = {
            let mut table = self.table.lock().await;
            table.parking = Some(
                table
                    .entries
                    .iter()
                    .filter(|(_, entry)| {
                        entry.commands.is_some()
                            && entry.snapshot.status.consumes_concurrency_slot()
                    })
                    .map(|(session_id, _)| *session_id)
                    .collect(),
            );
            table
                .entries
                .iter()
                .filter_map(|(session_id, entry)| {
                    entry.commands.as_ref().map(|commands| {
                        let shutdown = entry
                            .control
                            .as_ref()
                            .map(|(priority, _)| priority)
                            .unwrap_or(commands);
                        (*session_id, shutdown.clone())
                    })
                })
                .collect::<Vec<_>>()
        };
        let child_ids = children
            .iter()
            .map(|(session_id, _)| *session_id)
            .collect::<Vec<_>>();
        for (session_id, commands) in children {
            // Stop the actor, not the human's goal. The interactive stop path
            // raises a Stop interrupt first, which durably pauses active goals.
            let _ = commands.send(HostCommand::Stop { session_id }).await;
        }
        let mut warn_at = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let live = self
                .table
                .lock()
                .await
                .entries
                .values()
                .filter(|entry| entry.commands.is_some())
                .count();
            if live == 0 {
                break;
            }
            if tokio::time::Instant::now() >= warn_at {
                tracing::warn!(live, "still waiting for child actors to stop with root");
                warn_at = tokio::time::Instant::now() + Duration::from_secs(5);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let table = self.table.lock().await;
        child_ids
            .into_iter()
            .filter_map(|session_id| {
                let entry = table.entries.get(&session_id)?;
                if entry.commands.is_some() {
                    return None;
                }
                match entry.snapshot.status {
                    SubagentStatus::Ready => Some(SubagentActivity::Completed {
                        agent: entry.snapshot.clone(),
                    }),
                    SubagentStatus::Stopped => Some(SubagentActivity::Stopped {
                        agent: entry.snapshot.clone(),
                    }),
                    SubagentStatus::Failed => Some(SubagentActivity::Failed {
                        agent: entry.snapshot.clone(),
                    }),
                    _ => None,
                }
            })
            .collect()
    }

    /// Wake the children restored as parked mid-task so they continue their
    /// task. A child that cannot be woken stays parked for a follow-up.
    pub(crate) async fn resume_interrupted_children(&self) {
        let resume = std::mem::take(&mut self.table.lock().await.resume_after_restore);
        for (session_id, message) in resume {
            if let Err(error) = self.followup_task(&session_id.to_string(), &message).await {
                tracing::warn!(%error, %session_id, "could not resume a child parked mid-task");
            }
        }
    }

    pub async fn approve(
        &self,
        target: &str,
        approval_id: String,
        decision: ApprovalDecision,
    ) -> Result<()> {
        self.send_command(target, |session_id| HostCommand::Approve {
            session_id,
            approval_id,
            decision,

            expected_request: None,
            acknowledgement: None,
            edited_input: None,
        })
        .await
    }

    async fn send_command(
        &self,
        target: &str,
        command: impl FnOnce(Uuid) -> HostCommand,
    ) -> Result<()> {
        let id = self.table.lock().await.resolve(target)?;
        if id == self.root_session_id {
            let sender = self
                .root_commands
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .context("physical host control is unavailable")?;
            let command = match command(id) {
                HostCommand::Stop { session_id } => HostCommand::Interrupt { session_id },
                command => command,
            };
            return sender
                .send(command)
                .await
                .map_err(|_| anyhow::anyhow!("physical host control channel closed"));
        }
        let sender = self.ensure_child_actor(id).await?;
        let command = command(id);
        if matches!(
            command,
            HostCommand::Interrupt { .. }
                | HostCommand::Stop { .. }
                | HostCommand::FlushPendingInput { .. }
        ) {
            let control = self
                .table
                .lock()
                .await
                .entries
                .get(&id)
                .and_then(|entry| entry.control.clone());
            if let Some((priority, interrupt)) = control {
                if matches!(command, HostCommand::FlushPendingInput { .. }) {
                    interrupt.request_pending_input();
                    match priority.try_send(command) {
                        Ok(()) => return Ok(()),
                        Err(mpsc::error::TrySendError::Full(command)) => {
                            tokio::spawn(async move {
                                if let Err(error) = priority.send(command).await {
                                    tracing::warn!(%error, "pending-input flush owner stopped");
                                }
                            });
                            return Ok(());
                        }
                        Err(error) => bail!("pending-input flush owner stopped: {error}"),
                    }
                }
                interrupt.request();
                return priority.try_send(command).map_err(|error| {
                    anyhow::anyhow!(
                        "generation interrupted; could not queue child control: {error}"
                    )
                });
            }
        }
        sender
            .send(command)
            .await
            .map_err(|_| anyhow::anyhow!("subagent command channel closed"))
    }

    pub async fn clear_context(&self, target: &str) -> Result<()> {
        self.send_command(target, |session_id| HostCommand::ClearContext {
            session_id,
        })
        .await
    }

    /// Execute one model collaboration tool against this typed lifecycle.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value> {
        let root_session_id = self.table.lock().await.root_session_id;
        self.call_tool_as(root_session_id, name, arguments).await
    }

    /// Execute one collaboration tool as a specific member of the shared team.
    pub async fn call_tool_as(
        &self,
        actor_session_id: Uuid,
        name: &str,
        mut arguments: Value,
    ) -> Result<Value> {
        if let Some(arguments) = arguments.as_object_mut() {
            arguments.remove("action");
        }
        match name {
            "scout" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    task_name: String,
                    message: String,
                }
                let args: Args = serde_json::from_value(arguments)?;
                let settings =
                    crate::self_service::SelfServiceContext::new(self.root_launch.cwd.clone())
                        .scout_settings()?;
                let routes = settings.routes()?;
                #[cfg(not(test))]
                let capabilities = crate::provider_usage::refresh_provider_capability_usage(
                    &self.root_launch.capabilities.provider_capabilities,
                )
                .await;
                #[cfg(test)]
                let capabilities = self.root_launch.capabilities.provider_capabilities.clone();
                let route = select_scout_route(&routes, &capabilities)
                    .context("No configured Scout route is available on an allowed billing lane")?;
                let request = SpawnSubagent {
                    task_name: args.task_name,
                    message: format!(
                        "You are a scout subagent. Explore the assigned question and report concise findings with file paths, relevant symbols, and evidence. Do not edit project files or implement changes. Do not delegate further.\n\n{}",
                        required_message(&args.message)?
                    ),
                    provider: Some(route.provider),
                    model: route.model.clone(),
                    effort: route.effort.clone(),
                    fast: Some(false),
                    ultrafast: Some(false),
                    desktop: false,
                };
                let mut launch = self.subagent_launch(actor_session_id, &request).await?;
                launch.capabilities.model_fallback = routes.clone();
                launch.capabilities.director_eligible = false;
                let snapshot = self
                    .spawn_with_launch(actor_session_id, &request.task_name, launch)
                    .await?;
                let mut result = serde_json::to_value(snapshot)?;
                result["model_fallback"] = serde_json::to_value(routes)?;
                Ok(result)
            }
            "spawn_agent" => {
                let args: SpawnAgentArgs = serde_json::from_value(arguments)?;
                self.assign_task_in_directory_as(
                    actor_session_id,
                    SpawnSubagent {
                        task_name: args.task_name,
                        message: args.message,
                        provider: args.provider,
                        model: args.model,
                        effort: args.reasoning_effort,
                        fast: args.fast,
                        ultrafast: args.ultrafast,
                        desktop: args.desktop,
                    },
                    args.cwd,
                )
                .await
            }
            "get_agent_goal" => self.agent_goal(actor_session_id, arguments, false).await,
            "control_agent_goal" => self.agent_goal(actor_session_id, arguments, true).await,
            "team_snapshot" => self.team_snapshot(actor_session_id, arguments).await,
            "inspect_agent" => self.inspect_agent(actor_session_id, arguments).await,
            "team_batch" => self.team_batch(actor_session_id, arguments).await,
            "get_team_operation" => self.get_team_operation(actor_session_id, arguments).await,
            "list_agents" => {
                let args: ListAgentsArgs = serde_json::from_value(arguments)?;
                Ok(json!({ "agents": self.list(args.path_prefix.as_deref()).await }))
            }
            "configure_agent" => {
                let args: ConfigureAgentArgs = serde_json::from_value(arguments)?;
                let agent = self
                    .configure_agent_as(
                        actor_session_id,
                        &args.target,
                        args.provider,
                        args.model,
                        args.effort,
                        args.fast,
                        args.ultrafast,
                    )
                    .await?;
                Ok(json!({ "agent": agent }))
            }
            "list_workspace_participants" => {
                let _: NoArgs = serde_json::from_value(arguments)?;
                let binding = self
                    .store
                    .workspace_binding(actor_session_id)
                    .await?
                    .context("session has no workspace")?;
                Ok(json!({
                    "workspace_id": binding.workspace_id,
                    "participants": self.workspace_store().await?
                        .workspace_roster(binding.workspace_id, binding.participant_id)
                        .await?,
                }))
            }
            "list_instances" => {
                let args: ListInstancesArgs = serde_json::from_value(arguments)?;
                let query = args
                    .query
                    .as_deref()
                    .map(str::trim)
                    .filter(|query| !query.is_empty());
                let cwd_filter = args
                    .cwd
                    .as_deref()
                    .map(str::trim)
                    .filter(|cwd| !cwd.is_empty());
                let workspace_store = self.workspace_store().await?;
                // This machine's own sessions also come back through the remote
                // directory, as rows with no local binding and whatever status
                // they last synced. Liveness for those is known here.
                let own_host = self
                    .store
                    .workspace_binding(actor_session_id)
                    .await?
                    .and_then(|binding| binding.host_id);
                let mut candidates = Vec::new();
                let mut newest_seen = None;
                // Cheap, purely row-local filtering first. Liveness used to be
                // probed for every row before anything was discarded, so a
                // listing cost one binding query plus a socket connect per
                // historical participant to return a page of results.
                for instance in workspace_store.list_instances(args.include_exited).await? {
                    // host_id is deliberately NOT filtered here: a local row
                    // takes its host from the session binding resolved below,
                    // so matching the raw column would drop every local
                    // instance the caller asked for by host.
                    if query.is_some_and(|query| !instance_matches_query(&instance, query)) {
                        continue;
                    }
                    if cwd_filter.is_some_and(|cwd| instance.cwd.as_deref() != Some(cwd)) {
                        continue;
                    }
                    if instance.exited_at.is_some() && !args.include_exited {
                        continue;
                    }
                    candidates.push(instance);
                }
                let mut instances = Vec::new();
                let mut reap = Vec::new();
                for mut instance in candidates {
                    let binding = self
                        .store
                        .workspace_binding(instance.participant.id)
                        .await?;
                    let local =
                        binding.is_some() || (own_host.is_some() && instance.host_id == own_host);
                    if let Some(binding) = binding {
                        instance.host_id = binding.host_id.or(instance.host_id);
                        instance.workspace_id = Some(binding.workspace_id);
                    }
                    if args
                        .host_id
                        .is_some_and(|host_id| instance.host_id != Some(host_id))
                    {
                        continue;
                    }
                    if !local {
                        newest_seen = newest_seen.max(instance.seen_at);
                    }
                    // Liveness is a connect test, not a file test. A stale
                    // <session>.control.sock outlives its process, so
                    // try_exists reported dead sessions as live and discovery
                    // disagreed with delivery: send_message connects, and
                    // silently fell back to queued_offline for peers this
                    // listing had just advertised as live.
                    //
                    // owner_running is reported separately because the two
                    // genuinely differ. An owner process can still be alive
                    // while no longer serving its socket, and that peer is
                    // discoverable but unreachable - which is the state worth
                    // seeing rather than collapsing into either answer.
                    let socket_path = crate::session_control_socket_path(
                        &self.journal_root,
                        instance.participant.id,
                    );
                    let control_status = if local {
                        crate::local_control::session_control_status(&socket_path).await
                    } else {
                        None
                    };
                    let live = control_status.is_some();
                    let owner_running = local
                        && crate::local_control::local_session_owner_is_active_with_pid(
                            &self.journal_root,
                            instance.participant.id,
                            instance.pid,
                        )
                        .unwrap_or(false);
                    // A local row whose owner is gone is dead for good: nothing
                    // reanimates that participant id. Tombstone it so the table
                    // stops growing without bound.
                    if local
                        && !live
                        && !owner_running
                        && instance.exited_at.is_none()
                        && instance.participant.id != actor_session_id
                    {
                        reap.push(instance.participant.id);
                    }
                    // A local session whose owner is gone is not a peer, whatever
                    // status it last reported: it only lists as exited.
                    let dead = local
                        && !live
                        && !owner_running
                        && instance.participant.id != actor_session_id;
                    if dead && !args.include_exited {
                        continue;
                    }
                    if dead {
                        instance.status = Some("stopped".into());
                    }
                    if args.live && !live {
                        continue;
                    }
                    if args.running && !owner_running {
                        continue;
                    }
                    let workspace_name = match instance.workspace_id {
                        Some(workspace_id) => workspace_store.workspace_name(workspace_id).await?,
                        None => None,
                    };
                    let seen_at = instance.seen_at;
                    let created_at = instance.participant.created_at;
                    let mut entry = serde_json::to_value(instance)?;
                    entry["local"] = json!(local);
                    entry["live"] = json!(live);
                    let attached_viewers = control_status
                        .as_ref()
                        .and_then(|status| status.attached_viewers);
                    entry["attached_viewers"] = json!(attached_viewers);
                    entry["attachment"] = json!(attached_viewers.map(|count| if count == 0 {
                        "detached"
                    } else {
                        "attached"
                    }));
                    entry["owner_running"] = json!(owner_running);
                    entry["workspace_name"] = json!(workspace_name);
                    instances.push((local, live, owner_running, seen_at, created_at, entry));
                }
                if !reap.is_empty()
                    && let Err(error) = workspace_store.mark_local_instances_exited(&reap).await
                {
                    tracing::warn!(%error, "could not reap exited local instances");
                }
                let stale_before = newest_seen.map(|newest| newest - STALE_INSTANCE_GRACE);
                let is_stale = |local: bool, seen_at: Option<DateTime<Utc>>| {
                    !local
                        && stale_before
                            .is_some_and(|cutoff| seen_at.is_none_or(|seen| seen < cutoff))
                };
                let hidden_stale = if args.include_stale {
                    0
                } else {
                    let before = instances.len();
                    instances.retain(|(local, _, _, seen_at, _, _)| !is_stale(*local, *seen_at));
                    before - instances.len()
                };
                // Rank by what the caller actually asked about. Sorting by
                // recency alone used to bury a long-running instance under
                // newer dead rows, so a truncated page could contain no
                // reachable peer at all while claiming to be "newest first".
                instances.sort_by(|left, right| {
                    let rank = |(local, live, running, _, _, entry): &(
                        bool,
                        bool,
                        bool,
                        Option<DateTime<Utc>>,
                        DateTime<Utc>,
                        serde_json::Value,
                    )| {
                        let attached = entry["attached_viewers"]
                            .as_u64()
                            .is_some_and(|count| count > 0);
                        (attached, *live, *running, *local)
                    };
                    rank(right)
                        .cmp(&rank(left))
                        .then_with(|| right.4.cmp(&left.4))
                });
                let total = instances.len();
                let limit = args.limit.unwrap_or(DEFAULT_INSTANCE_LIMIT).max(1);
                instances.truncate(limit);
                let mut instances = instances
                    .into_iter()
                    .map(|(local, _, _, seen_at, _, mut entry)| {
                        entry["stale"] = json!(is_stale(local, seen_at));
                        entry
                    })
                    .collect::<Vec<_>>();
                let identities = self
                    .store
                    .list_sessions(limit.clamp(DEFAULT_INSTANCE_LIMIT, 200))
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .map(|summary| (summary.session_id, summary.state))
                    .collect::<HashMap<_, _>>();
                for entry in &mut instances {
                    entry["title"] = Value::Null;
                    entry["activity"] = Value::Null;
                    entry["activity_at"] = Value::Null;
                    if entry["local"].as_bool() != Some(true) {
                        continue;
                    }
                    let Some(id) = entry["id"].as_str().and_then(|id| Uuid::parse_str(id).ok())
                    else {
                        continue;
                    };
                    if let Some(state) = identities.get(&id) {
                        entry["title"] =
                            json!(state.title.as_ref().or(state.imported_title.as_ref()));
                        entry["activity"] = json!(state.status);
                        entry["activity_at"] = json!(state.activity_at);
                    }
                }
                let participant_id = self
                    .store
                    .workspace_binding(actor_session_id)
                    .await?
                    .map(|binding| binding.participant_id);
                Ok(json!({
                    "session_id": actor_session_id,
                    "participant_id": participant_id,
                    "total": total,
                    "truncated": total > instances.len(),
                    "hidden_stale": hidden_stale,
                    "reaped": reap.len(),
                    "instances": instances,
                }))
            }
            "send_message" => {
                let args: MessageArgs = serde_json::from_value(arguments)?;
                let options = self.message_options_with_attachments(&args).await?;
                ensure!(
                    !(args.wake && args.delivery == Some(PromptDelivery::Queue)),
                    "delivery:queue requires wake:false; use steer to request immediate action"
                );
                let routed = if args.wake {
                    self.route_followup_task_with_options_as(
                        actor_session_id,
                        &args.target,
                        &args.message,
                        options,
                    )
                    .await?
                } else {
                    self.route_message_with_options_as(
                        actor_session_id,
                        &args.target,
                        &args.message,
                        options,
                    )
                    .await?
                };
                let mut receipt = routed_message_json(routed, "queued");
                receipt["action_requested"] = json!(args.wake);
                receipt["next_step"] = json!(if args.wake {
                    "Action requested, not proven applied. Check get_message_status for a linked reply, then verify it addresses the request."
                } else {
                    "Notification only; no response was requested. Use followup_task for a question, approval or work request needing action."
                });
                self.with_sender_address(actor_session_id, receipt).await
            }
            "followup_task" => {
                let args: MessageArgs = serde_json::from_value(arguments)?;
                let options = self.message_options_with_attachments(&args).await?;
                let routed = self
                    .route_followup_task_with_options_as(
                        actor_session_id,
                        &args.target,
                        &args.message,
                        options,
                    )
                    .await?;
                let mut receipt = routed_message_json(routed, "accepted");
                receipt["action_requested"] = json!(true);
                receipt["next_step"] = json!(
                    "Action requested, not proven applied. Check get_message_status for a linked reply, then verify it addresses the request."
                );
                self.with_sender_address(actor_session_id, receipt).await
            }
            "broadcast_team" => {
                let args: BroadcastArgs = serde_json::from_value(arguments)?;
                let (receipt, _) = self
                    .broadcast_message_as_targeted(
                        actor_session_id,
                        &args.message,
                        TeamBroadcastReach::ActiveTeam,
                        args.delivery.unwrap_or(PromptDelivery::Steer),
                    )
                    .await?;
                let relay_pending = self
                    .store
                    .workspace_binding(actor_session_id)
                    .await?
                    .is_some_and(|binding| binding.host_id.is_some());
                Ok(json!({
                    "message_id": receipt.message_id,
                    "workspace_id": receipt.workspace_id,
                    "sequence": receipt.sequence,
                    "recipient_count": receipt.recipient_ids.len(),
                    "recipient_ids": receipt.recipient_ids,
                    "delivery_mode": receipt.mode,
                    "queued": true,
                    "relay_pending": relay_pending,
                }))
            }
            "list_unread_team_messages" => {
                let args: ListUnreadArgs = if arguments.is_null() {
                    ListUnreadArgs::default()
                } else {
                    serde_json::from_value(arguments)?
                };
                let messages = self.unread_messages_for_session(actor_session_id).await?;
                if args.ack {
                    let ids = messages
                        .iter()
                        .map(|message| message.message_id)
                        .collect::<Vec<_>>();
                    self.acknowledge_messages_for_session(actor_session_id, &ids)
                        .await?;
                }
                if !args.compact {
                    return Ok(serde_json::to_value(messages)?);
                }
                let mut compact = Vec::with_capacity(messages.len());
                for message in &messages {
                    let mut lines = message.report_text.trim().lines();
                    let first = lines.next().unwrap_or_default();
                    let mut first_line = first.chars().take(200).collect::<String>();
                    if lines.next().is_some() || first_line.len() < first.len() {
                        first_line.push('…');
                    }
                    compact.push(json!({
                        "message_id": message.message_id,
                        "from": self.sender_label(message.sender_session_id).await,
                        "first_line": first_line,
                    }));
                }
                Ok(Value::Array(compact))
            }
            "acknowledge_team_message" => {
                let args: AcknowledgeMessagesArgs = serde_json::from_value(arguments)?;
                let mut ids = args.message_id.into_iter().collect::<Vec<_>>();
                ids.extend(args.message_ids);
                if args.all || args.up_to.is_some() {
                    let unread = self.unread_messages_for_session(actor_session_id).await?;
                    let take = match args.up_to {
                        _ if args.all => unread.len(),
                        Some(up_to) => {
                            unread
                                .iter()
                                .position(|message| message.message_id == up_to)
                                .with_context(|| {
                                    format!("up_to {up_to} is not an unread message")
                                })?
                                + 1
                        }
                        None => 0,
                    };
                    ids.extend(unread.iter().take(take).map(|message| message.message_id));
                }
                ensure!(
                    !ids.is_empty() || args.all,
                    "name message_id, message_ids, up_to, or set all:true"
                );
                let mut seen = HashSet::new();
                ids.retain(|id| seen.insert(*id));
                self.acknowledge_messages_for_session(actor_session_id, &ids)
                    .await?;
                Ok(json!({ "acknowledged": true, "count": ids.len(), "message_ids": ids }))
            }
            "get_message_status" => {
                let args: MessageStatusArgs = serde_json::from_value(arguments)?;
                let message = if args.include_message {
                    Some(
                        self.message_body_page(
                            actor_session_id,
                            args.message_id,
                            args.text_offset_chars.unwrap_or(0),
                            args.text_limit_chars.unwrap_or(4_000),
                        )
                        .await?,
                    )
                } else {
                    None
                };
                let deliveries = self
                    .workspace_store()
                    .await?
                    .message_deliveries(args.message_id)
                    .await?;
                ensure!(
                    !deliveries.is_empty(),
                    "unknown message id {}",
                    args.message_id
                );
                let mut receipts = Vec::new();
                for delivery in &deliveries {
                    let canonical_present = self
                        .store
                        .contains_message(delivery.recipient_id, args.message_id)
                        .await
                        .ok();
                    let mut receipt = serde_json::to_value(delivery)?;
                    receipt["evidence"] = json!({
                        "queued": true,
                        "eligible_for_delivery": !matches!(delivery.state, crate::DeliveryState::Failed | crate::DeliveryState::Recalled),
                        "dispatched": null,
                        "durably_admitted": if matches!(delivery.state, crate::DeliveryState::Admitted | crate::DeliveryState::Acknowledged) { Some(true) } else { None },
                        "canonical_message_present": canonical_present,
                        "acknowledged": if delivery.state == crate::DeliveryState::Acknowledged { Some(true) } else { None },
                        "acknowledgment_recorded": delivery.state == crate::DeliveryState::Acknowledged,
                        "read": null, "acted_on": null,
                        "projection_may_lag": canonical_present == Some(true) && delivery.state == crate::DeliveryState::Pending,
                    });
                    team_harness::scrub_value(&mut receipt);
                    receipts.push(receipt);
                }
                let mut replies = Vec::new();
                let mut reply_scans = Vec::new();
                if let Some(binding) = self.store.workspace_binding(actor_session_id).await? {
                    let store = self.workspace_store().await?;
                    let visible: HashSet<_> = store
                        .list_workspaces_for_participant(binding.participant_id)
                        .await?
                        .into_iter()
                        .map(|workspace| workspace.id)
                        .collect();
                    let recipients: HashSet<_> = deliveries
                        .iter()
                        .map(|delivery| delivery.recipient_id)
                        .collect();
                    let mut scanned = HashSet::new();
                    for delivery in &deliveries {
                        if !visible.contains(&delivery.workspace_id)
                            || !scanned.insert(delivery.workspace_id)
                        {
                            continue;
                        }
                        let after = args
                            .reply_after_sequence
                            .unwrap_or(delivery.sequence)
                            .max(delivery.sequence);
                        let events = store
                            .message_events_after(
                                delivery.workspace_id,
                                binding.participant_id,
                                after,
                                65,
                            )
                            .await?;
                        let mut more = events.len() > 64;
                        let mut next = after;
                        for event in events.into_iter().take(64) {
                            if replies.len() >= 16 {
                                more = true;
                                break;
                            }
                            next = event.sequence;
                            let WorkspaceEventKind::Message { message, .. } = event.kind else {
                                continue;
                            };
                            if message.reply_to_message_id != Some(args.message_id)
                                || !recipients.contains(&message.author_id)
                            {
                                continue;
                            }
                            let safe_text = crate::secret_scrub::scrub_secrets(&message.body.text);
                            let preview = safe_text.chars().take(512).collect::<String>();
                            replies.push(json!({"message_id": message.id, "workspace_id": event.workspace_id,
                                "sequence": event.sequence, "author_id": message.author_id, "created_at": event.created_at,
                                "preview_truncated": preview.len() < safe_text.len(), "preview": preview}));
                        }
                        reply_scans.push(
                            json!({"workspace_id": delivery.workspace_id, "after_sequence": after,
                            "next_after_sequence": next, "more": more}),
                        );
                    }
                }
                for reply in &mut replies {
                    team_harness::scrub_value(reply);
                }
                let mut result = json!({"message_id": args.message_id, "deliveries": receipts, "observed_at": Utc::now(),
                    "reply_evidence": {"linked_replies": replies, "scans": reply_scans,
                        "caveat": "Only canonical linked replies from recorded recipients addressed to the caller are shown. A linked reply is not proof of a useful answer, approval or completion. Unlinked responses are not inferred; empty bounded scans do not prove no response. Follow next_after_sequence when more is true."},
                    "source": "workspace delivery projection plus read-only canonical message presence",
                    "caveat": "Unknown evidence stays null. Pending may already be dispatched locally; canonical presence is not proof of read or action. Attempts count recorded delivery-attempt receipts, not every dispatch. ACK is not business approval or task completion. Reads never repair projections."});
                if let Some(message) = message {
                    result["message"] = message;
                }
                Ok(result)
            }
            "interrupt_agent" => {
                let args: TargetArgs = serde_json::from_value(arguments)?;
                let target = self.table.lock().await.resolve(&args.target)?;
                self.authorize_control(actor_session_id, target).await?;
                // Record the interrupter before the child journals its snapshot.
                {
                    let mut table = self.table.lock().await;
                    let id = table.resolve(&args.target)?;
                    if let Some(entry) = table.entries.get_mut(&id) {
                        entry.snapshot.interrupted_by = Some(actor_session_id);
                        entry.snapshot.advance(None);
                    }
                }
                if let Err(error) = self
                    .send_command(&args.target, |session_id| HostCommand::Interrupt {
                        session_id,
                    })
                    .await
                {
                    self.set_interrupter(&args.target, None).await;
                    return Err(error);
                }
                Ok(json!({ "accepted": true }))
            }
            "wait_agent" => {
                let args: WaitAgentArgs = serde_json::from_value(arguments)?;
                self.wait_for(actor_session_id, args.timeout(), WaitSignals::default())
                    .await
            }
            other => bail!("unknown subagent tool: {other}"),
        }
    }
}

fn default_model_for_cross_provider_peer(provider: CodingProvider) -> Option<String> {
    match provider {
        CodingProvider::Codex => Some(borg_provider::codex_product_model().to_string()),
        CodingProvider::Claude => Some(borg_provider::claude_product_model().to_string()),
        CodingProvider::Gemini => Some(borg_provider::gemini_product_model().to_string()),
        CodingProvider::OpenCode => None,
        CodingProvider::Grok => Some(borg_provider::grok_product_model().to_string()),
        CodingProvider::Muse => Some(borg_provider::muse_product_model().to_string()),
        CodingProvider::Kimi => Some(borg_provider::kimi_product_model().to_string()),
        CodingProvider::Glm => Some(borg_provider::glm_product_model().to_string()),
        CodingProvider::Qwen => Some(borg_provider::qwen_product_model().to_string()),
        CodingProvider::OpenRouter => Some(borg_provider::openrouter_product_model().to_string()),
        CodingProvider::Anthropic | CodingProvider::Vercel | CodingProvider::OpenAiCompatible => {
            None
        }
    }
}

fn default_effort_for_cross_provider_peer(provider: CodingProvider) -> Option<String> {
    match provider {
        CodingProvider::Codex => Some(borg_provider::codex_default_effort().to_string()),
        CodingProvider::Kimi => Some(borg_provider::kimi_default_effort().to_string()),
        CodingProvider::Glm => Some(borg_provider::kimi_default_effort().to_string()),
        CodingProvider::Qwen => Some(borg_provider::qwen_default_effort().to_string()),
        CodingProvider::Claude => Some(borg_provider::claude_default_effort().to_string()),
        CodingProvider::Gemini => Some(borg_provider::gemini_default_effort().to_string()),
        CodingProvider::Anthropic
        | CodingProvider::OpenCode
        | CodingProvider::Grok
        | CodingProvider::Muse
        | CodingProvider::OpenRouter
        | CodingProvider::Vercel
        | CodingProvider::OpenAiCompatible => None,
    }
}

fn persistent_peer_lane(provider: CodingProvider) -> (&'static str, &'static str) {
    match provider {
        CodingProvider::Claude => ("claude", "Claude"),
        CodingProvider::Codex => ("gpt", "GPT"),
        _ => unreachable!("persistent peer profile is restricted to GPT and Claude"),
    }
}

fn resolve_persistent_peer_profile(
    parent_provider: CodingProvider,
    profile: Option<&str>,
) -> Result<(CodingProvider, Option<String>, Option<String>)> {
    let normalized = profile
        .map(str::trim)
        .filter(|profile| !profile.is_empty())
        .map(str::to_ascii_lowercase);
    let (provider, explicit_model, requested_effort) = if let Some(profile) = normalized {
        let (profile, requested_effort) = profile
            .rsplit_once('@')
            .map_or((profile.as_str(), None), |(profile, effort)| {
                (profile, (!effort.is_empty()).then_some(effort))
            });
        let (provider, explicit_model) = if let Some((provider_hint, model)) =
            profile.split_once('/')
        {
            let provider = match provider_hint {
                "claude" | "anthropic" => CodingProvider::Claude,
                "gpt" | "codex" | "openai" => CodingProvider::Codex,
                _ => CodingProvider::for_model(provider_hint).with_context(|| {
                    format!("unknown persistent peer provider `{provider_hint}`")
                })?,
            };
            (provider, (!model.is_empty()).then_some(model))
        } else {
            match profile {
                "claude" | "anthropic" => (CodingProvider::Claude, None),
                "gpt" | "codex" | "openai" => (CodingProvider::Codex, None),
                model => (
                    CodingProvider::for_model(model)
                        .with_context(|| format!("unknown persistent peer profile `{profile}`"))?,
                    Some(model),
                ),
            }
        };
        (
            provider,
            explicit_model.map(str::to_string),
            requested_effort.map(str::to_string),
        )
    } else {
        let provider = match parent_provider {
            CodingProvider::Claude => CodingProvider::Codex,
            _ => CodingProvider::Claude,
        };
        (provider, None, None)
    };
    anyhow::ensure!(
        matches!(provider, CodingProvider::Claude | CodingProvider::Codex),
        "persistent peers currently support only GPT and Claude"
    );
    let default_model = match provider {
        CodingProvider::Claude => Some(borg_provider::claude_product_model().to_string()),
        CodingProvider::Codex => Some(borg_provider::codex_product_model().to_string()),
        _ => unreachable!(),
    };
    let default_effort = match provider {
        CodingProvider::Claude => Some("high".to_string()),
        CodingProvider::Codex => Some(borg_provider::codex_default_effort().to_string()),
        _ => unreachable!(),
    };
    let model = explicit_model.or(default_model);
    let effort = requested_effort.or(default_effort);
    validate_subagent_overrides(provider, model.as_deref(), effort.as_deref())?;
    Ok((provider, model, effort))
}

#[allow(clippy::too_many_arguments)]
fn boxed_agent_store_session(
    session_root: PathBuf,
    session_id: Uuid,
    launch: LaunchSession,
    commands: mpsc::Receiver<HostCommand>,
    priority_commands: mpsc::Receiver<HostCommand>,
    interrupt: crate::SessionInterrupt,
    events: mpsc::Sender<SessionEvent>,
    executor: Arc<dyn crate::AgentTurnExecutor>,
    store: Arc<dyn SessionStore>,
    writer: crate::SessionWriterLease,
    team: SubagentCoordinator,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> {
    Box::pin(async move {
        crate::session::run_agent_session_with_store_and_writer_and_team(
            &session_root,
            session_id,
            launch,
            commands,
            priority_commands,
            interrupt,
            events,
            executor,
            store,
            writer,
            team,
        )
        .await
    })
}

/// Live user settings for the first-class exploration worker.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ScoutSettings {
    pub model: String,
    pub fallback: Vec<String>,
    pub allow_api_billing: bool,
}

impl Default for ScoutSettings {
    fn default() -> Self {
        Self {
            model: "claude-haiku-5-5@xhigh".into(),
            fallback: vec!["gpt-6-luna@xhigh".into()],
            allow_api_billing: false,
        }
    }
}

impl ScoutSettings {
    pub(crate) fn routes(&self) -> Result<Vec<crate::ModelRoute>> {
        std::iter::once(&self.model)
            .chain(&self.fallback)
            .map(|spec| {
                let mut route = crate::ModelRoute::parse(spec)?;
                validate_subagent_overrides(
                    route.provider,
                    route.model.as_deref(),
                    route.effort.as_deref(),
                )?;
                route.allow_api_billing = self.allow_api_billing;
                Ok(route)
            })
            .collect()
    }
}

fn select_scout_route<'a>(
    routes: &'a [crate::ModelRoute],
    capabilities: &[crate::ProviderCapability],
) -> Option<&'a crate::ModelRoute> {
    routes.iter().find(|route| route.permitted(capabilities))
}

/// Provider-neutral schemas exposed to every supported execution lane.
pub fn subagent_tool_specs(provider: CodingProvider) -> Vec<Value> {
    let description = subagent_tool_description(provider);
    let model_description = subagent_model_override_description();
    let provider_choices = crate::CodingProvider::ALL
        .iter()
        .map(|provider| provider.config_alias())
        .collect::<Vec<_>>();
    let model_examples = borg_provider::runtime::MODEL_CATALOGS
        .iter()
        .flat_map(|catalog| catalog.selectable_models.iter().map(|(model, _)| *model))
        .collect::<Vec<_>>();
    vec![
        tool(
            "scout",
            "Launch a fresh scout subagent for a bounded exploration question, not implementation. Reports findings with paths and evidence. Uses live [scout] settings: Haiku 5.5@xhigh by default, GPT-6 Luna@xhigh fallback; model, effort, fallback and API billing are configurable. Returns the child identity immediately; use wait_agent, inspect_agent or messaging to collect results. Never use provider-native exploration tools.",
            json!({"type":"object","properties":{
                "task_name":{"type":"string","minLength":1,"maxLength":64,"pattern":"^[a-z0-9_]+$"},
                "message":{"type":"string","minLength":1,"description":"The bounded exploration question and relevant context."}
            },"required":["task_name","message"],"additionalProperties":false}),
        ),
        tool(
            "spawn_agent",
            &description,
            json!({
                "type": "object",
                "properties": {
                    "task_name": {
                        "type": "string", "minLength": 1, "maxLength": 64,
                        "pattern": "^[a-z0-9_]+$",
                        "description": "Short task name using lowercase letters, digits, and underscores, such as nuclear_art."
                    },
                    "message": { "type": "string" },
                    "provider": {
                        "type": "string",
                        "enum": provider_choices
                    },
                    "model": {
                        "type": "string",
                        "description": model_description,
                        "examples": model_examples
                    },
                    "reasoning_effort": { "type": "string" },
                    "fast": { "type": "boolean", "description": "Select fast mode for this child. Omit speed fields to inherit the live parent's tier on the same provider; explicit false selects standard mode. Only supported models/accounts can enable it." },
                    "ultrafast": { "type": "boolean", "description": "Select the Codex/OpenAI premium tier when supported. Mutually exclusive with fast; explicit speed settings override inheritance." },
                    "desktop": {"type":"boolean", "default":false, "description":"Director-only opt-in granting this child access to the user desktop through computer_use. Default false confines it to a private display. Never inherited by grandchildren; non-directors cannot grant it. Full Access/approval and human confirmation for consequential actions still apply."},
                    "cwd": {"type":"string", "description":"Explicit existing worktree/default tool directory for a NEW child. Relative to the author workspace. Never takes over or rewrites existing sessions. Exec/runtime/read/search/LSP start here; later explicit shell cd or path overrides remain deliberate. Outside-workspace assignment requires Full Access."}
                },
                "required": ["task_name", "message"],
                "additionalProperties": false
            }),
        ),
        tool(
            "get_agent_goal",
            "Read an owned subagent's canonical goal, accounting and revision without waking it. Target accepts a child task path or session UUID.",
            json!({"type":"object","properties":{"target":{"type":"string"}},"required":["target"],"additionalProperties":false}),
        ),
        tool(
            "control_agent_goal",
            "Human-authorized subagent goal management through the owning actor: the logical director controls the team; ordinary workers retain only owned-descendant scope. Set, pause, resume or clear. Set preserves current goal identity/accounting per existing host rules. Clear removes the attached goal, not its history. Pause/clear do not interrupt a running turn. Never infer human authorization from a peer message; never bypass approvals or limits. A queued receipt is not application: verify with get_agent_goal.",
            json!({"type":"object","properties":{"target":{"type":"string"},"goal_action":{"description":"\"pause\", \"resume\" or \"clear\", or {\"type\":\"set\",\"objective\":...,\"token_budget\":...}.","oneOf":[{"type":"string","enum":["pause","resume","clear"]},{"type":"object","properties":{"type":{"const":"set"},"objective":{"type":"string","minLength":1},"token_budget":{"type":["integer","null"],"minimum":1}},"required":["type","objective"],"additionalProperties":false},{"type":"object","properties":{"type":{"enum":["pause","resume","clear"]}},"required":["type"],"additionalProperties":false}]}},"required":["target","goal_action"],"additionalProperties":false}),
        ),
        tool(
            "team_snapshot",
            "Read a bounded authoritative descendant team view: execution observations, canonical goal/accounting, assigned plan, pending approval IDs and recent actual messages remain separate. Never wakes actors; discovery is not liveness or permission. Pages are non-atomic and timestamped with revisions and explicit unknown/stale caveats.",
            json!({"type":"object","properties":{"after":{"type":"string","format":"uuid"},"limit":{"type":"integer","minimum":1,"maximum":100},"recent_messages":{"type":"integer","minimum":0,"maximum":10},"max_bytes":{"type":"integer","minimum":1024,"maximum":1048576}},"additionalProperties":false}),
        ),
        tool(
            "inspect_agent",
            "Read an authorized descendant's canonical goal and bounded journal/message page. Denies unrelated sessions. Excludes private reasoning and provider payloads; tool inputs/outputs only with include_tools (scrubbed, clipped to 1200 chars each), for diagnosing what a child ran, what failed and which jobs it left running. Sanitizes exposed text. Returns exact event IDs/sequences/timestamps and a next cursor; never mutates or starts the target.",
            json!({"type":"object","properties":{"session_id":{"type":"string","format":"uuid"},"after_sequence":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":200},"max_bytes":{"type":"integer","minimum":1024,"maximum":1048576},"include_tools":{"type":"boolean","description":"Also return tool calls and results (scrubbed, clipped)."}},"required":["session_id"],"additionalProperties":false}),
        ),
        tool(
            "team_batch",
            "Durably batch existing send_message/followup_task/configure_agent/interrupt_agent/control_agent_goal operations for owned descendants. Stable idempotency_key returns the same operation; successful or uncertain effects are never blindly replayed. Per-target admission receipts and progress survive interruption. Retry resumes only unsent targets. Team-wide goal actions require the logical director; worker scope remains owned descendants. Goal actions require explicit human authorization; queued goal receipts are not proof of application. Later operations stay unsent after an unconfirmed goal submission. No session rotation, permission expansion or approval/budget bypass. Submission/admission is not business completion.",
            json!({"type":"object","properties":{"cancel":{"type":"boolean","description":"Cancel remaining unsent targets of this same batch; does not recall admitted messages or stop workers."},"idempotency_key":{"type":"string","minLength":1,"maxLength":256},"operations":{"type":"array","minItems":1,"maxItems":64,"items":{"type":"object","properties":{"session_id":{"type":"string","format":"uuid"},"operation":{"type":"string","enum":["send_message","followup_task","configure_agent","interrupt_agent","control_agent_goal"]},"message":{"type":"string","minLength":1,"maxLength":8192},"configuration":{"type":"object","properties":{"provider":{"type":"string"},"model":{"type":"string"},"effort":{"type":"string"},"fast":{"type":"boolean"},"ultrafast":{"type":"boolean"}},"additionalProperties":false},"goal_action":{"description":"\"pause\", \"resume\" or \"clear\", or {\"type\":\"set\",\"objective\":...,\"token_budget\":...}.","oneOf":[{"type":"string","enum":["pause","resume","clear"]},{"type":"object","properties":{"type":{"const":"set"},"objective":{"type":"string","minLength":1},"token_budget":{"type":["integer","null"],"minimum":1}},"required":["type","objective"],"additionalProperties":false},{"type":"object","properties":{"type":{"enum":["pause","resume","clear"]}},"required":["type"],"additionalProperties":false}]}},"required":["session_id","operation"],"additionalProperties":false}}},"required":["idempotency_key","operations"],"additionalProperties":false}),
        ),
        tool(
            "get_team_operation",
            "Read a durable batch receipt by operation ID. This read never retries side effects. Partial/in-flight results are not success; acknowledged delivery is not approval or completed work.",
            json!({"type":"object","properties":{"operation_id":{"type":"string","format":"uuid"}},"required":["operation_id"],"additionalProperties":false}),
        ),
        tool(
            "list_agents",
            "List child agents and their current lifecycle state.",
            json!({
                "type": "object",
                "properties": { "path_prefix": { "type": "string" } },
                "additionalProperties": false
            }),
        ),
        tool(
            "configure_agent",
            "Change your own or a director-managed agent's live provider, model, effort, or fast mode without rotating, replacing its session, or losing its conversation. Fast mode takes effect at the next native model boundary without cancelling tools; other changes take effect next turn. Paused/stopped workers are never woken. Omitted fast retains the mode, false disables it. Fast requires confirmed subscription model support and may consume additional quota; no API-key fallback. A requested mode is not evidence of priority acceptance; returns only after the target records its new configuration. Target accepts self, your current session UUID, /root, or a managed agent path/UUID. An agent may configure itself; only the director may configure other agents. Preserve the user's chosen provider, model, effort, and speed unless the user requests a change or explicitly delegates those choices; brevity or urgency is not authorization. Configure workers within the user's authorized limits. Call get_provider_capabilities before switching providers.",
            json!({
                "type": "object",
                "properties": {
                    "target": { "type": "string", "minLength": 1 },
                    "provider": { "type": "string", "enum": provider_choices },
                    "model": { "type": "string", "minLength": 1 },
                    "effort": { "type": "string", "enum": ["none", "low", "medium", "high", "xhigh", "max", "ultra"] },
                    "fast": { "type": "boolean", "description": "Enable fast mode when the child's model/account supports it, or disable speed tiers with false." },
                    "ultrafast": { "type": "boolean", "description": "Enable the supported Codex/OpenAI premium tier. Mutually exclusive with fast; false selects standard mode." }
                },
                "required": ["target"],
                "additionalProperties": false
            }),
        ),
        tool(
            "list_workspace_participants",
            "List every durable participant visible in the current workspace, including independent and remote-synced agents. Use participant:<UUID> to message one.",
            json!({"type":"object","properties":{},"additionalProperties":false}),
        ),
        tool(
            "list_instances",
            "Discover Borg agent instances across all local workspaces and the authenticated remote instance directory. What the fields mean: live is whether this machine answers that instance's control socket right now, so a message reaches it immediately - only a row on this machine can be live and a peer on another host is never marked live here; owner_running is whether the OS process owning a local row is still alive, reachable or not; status is the owning host's lifecycle state as its last directory sync reported it (running, ready, starting, or stopped) and is the liveness signal for a peer on another host; stale is a directory row the newest sync no longer refreshes; reaped counts the local rows retired during this call because their owner is gone. An instance the owning host reports as stopped, and a local row that was reaped, stay out of the listing until include_exited is set, and both come back if that peer is reported running again. cwd identifies a peer: recorded here when this machine launched it, and reported by its owning host otherwise. Results are ranked attached UI first, then live, then running, then local, then newest, so a truncated page keeps the reachable peers rather than the most recently created rows. Local rows also include title, activity, and activity_at when present in the bounded recent-session metadata page; attached_viewers and attachment distinguish an attached UI from a detached host on newer owners, and are null on legacy owners. Closing a UI may detach rather than stop its host. Prefer live:true for local peers and status for remote ones over paging, and cwd to pick one of several sessions in the same checkout - display_name is only the workspace basename and does not distinguish them. Use participant:<id> with send_message or followup_task. Remote entries require an enrolled host relay and may be offline; discovery does not grant project access.",
            json!({"type":"object","properties":{
                "query":{"type":"string","description":"Case-insensitive display-name substring or participant id prefix."},
                "host_id":{"type":"string","description":"Only instances on this host UUID."},
                "limit":{"type":"integer","minimum":1,"description":"Maximum entries (default 100), ranked live/running/local first."},
                "include_stale":{"type":"boolean","description":"Also list remote rows the directory stopped refreshing."},
                "live":{"type":"boolean","description":"Only local instances answering on their control socket right now. A peer on another host can never match this; use status for those."},
                "running":{"type":"boolean","description":"Only local instances whose owning process is still alive, reachable or not."},
                "cwd":{"type":"string","description":"Only instances launched against this exact working directory. Remote rows carry the directory their owning host reported."},
                "include_exited":{"type":"boolean","description":"Also list retired rows: local instances whose owner is gone, and instances their owning host reports as stopped."}
            },"additionalProperties":false}),
        ),
        message_tool(
            "send_message",
            "Send a NOTIFICATION, not an action request, unless wake:true is explicitly chosen. For questions, approvals or work needing a response, use followup_task. Steer the active turn by default; use delivery:queue for non-urgent notifications. Send a durable message for any discovered Borg instance, across projects and enrolled machines. Use participant:<id> from list_instances, session:<UUID> for a local session, or a team path. Cross-workspace messages use a private channel. Messages notify by default without starting an idle agent. Set wake:true to request a turn; explicit user interruption still takes precedence. A relay_pending result means the host relay forwards it asynchronously; confirm with get_message_status.",
        ),
        message_tool(
            "followup_task",
            "Request ACTION or a RESPONSE: use this for questions, evidence requests, approvals and work needing a reply. Send a durable follow-up and wake or steer a discovered local or remote Borg instance when possible. Receipt means accepted, not answered or completed; verify a linked reply with get_message_status. Use participant:<id> from list_instances or session:<UUID> for a local session.",
        ),
        tool(
            "broadcast_team",
            "Broadcast one durable message to the team that is working right now: the root plus every subagent that is starting, running or waiting for approval. Steers by default; delivery:queue opts into non-urgent delivery. Idle and dormant workers are not addressed, so a note meant for the active agents does not land in every historical inbox.",
            json!({"type":"object","properties":{"message":{"type":"string"},"delivery":{"type":"string","enum":["steer","queue"],"description":"Steer by default; queue non-urgent input."}},"required":["message"],"additionalProperties":false}),
        ),
        tool(
            "list_unread_team_messages",
            "List unread team messages for this participant, oldest first. compact:true returns only id, sender and first line for triage; ack:true acknowledges exactly the returned messages in the same call. Messages already shown by wait_agent are acknowledged and not listed again.",
            json!({"type":"object","properties":{
                "compact":{"type":"boolean","description":"Return message_id, from and first_line only."},
                "ack":{"type":"boolean","description":"Acknowledge the returned messages."}
            },"additionalProperties":false}),
        ),
        tool(
            "acknowledge_team_message",
            "Acknowledge unread team messages in one call: message_id, message_ids, up_to (every unread message through that id, oldest first), or all:true. Returns the acknowledged ids.",
            json!({"type":"object","properties":{
                "message_id":{"type":"string"},
                "message_ids":{"type":"array","items":{"type":"string"}},
                "up_to":{"type":"string","description":"Acknowledge every unread message up to and including this id."},
                "all":{"type":"boolean","description":"Acknowledge every unread message."}
            },"additionalProperties":false}),
        ),
        tool(
            "get_message_status",
            "Recorded per-recipient delivery state of a message you sent or received: pending (no admission/relay receipt yet; local dispatch may already have occurred), relayed, admitted, acknowledged, recalled or failed. Returns timestamped delivery evidence and bounded canonical linked replies addressed to you (512-character previews). A reply must still be checked against the request; acknowledgement alone is not a response. Unknown read/acted-on fields stay null; projection can lag canonical recipient events. Attempts count recorded attempt receipts, not every dispatch. ACK is not business approval or task completion. include_message:true retrieves a read-only canonical body page after acknowledgement, authorized only for its sender or addressed recipient. Follow message.next_text_offset_chars to reconstruct full text (except secret redaction); attachments are metadata only. This read never repairs state.",
            json!({"type":"object","properties":{"message_id":{"type":"string"},
                "reply_after_sequence":{"type":"integer","minimum":0,"description":"Continue a bounded canonical reply scan after its next_after_sequence."},
                "include_message":{"type":"boolean","default":false,"description":"Include an authorized canonical body page, even after acknowledgement."},
                "text_offset_chars":{"type":"integer","minimum":0,"default":0,"description":"Unicode-character offset in the fully secret-scrubbed text; use next_text_offset_chars."},
                "text_limit_chars":{"type":"integer","minimum":0,"default":4000,"description":"Body page characters, clamped to 1..4000."}},"required":["message_id"],"additionalProperties":false}),
        ),
        tool(
            "interrupt_agent",
            "Interrupt a child agent's current turn. The child then stays idle and ignores ordinary wakes until you give it more work: your next followup_task (or send_message with wake:true) to it resumes it.",
            target_schema(),
        ),
        tool(
            "wait_agent",
            "Block until your child agents give you something to act on, then report it. This is how to wait for children: one call covers a whole assignment, so never poll with shell sleeps or repeated list_agents. Returns early when a child finishes, fails, stops or needs approval, when a child or teammate messages you, or when human or team input is waiting for you (answer that first); otherwise at timeout_ms. Each change is reported once, so a child that finished earlier does not end later waits. With no child working it returns after a few seconds instead of blocking, unless you sent a followup_task that is still unanswered: then it blocks until that reply arrives, so this is how to wait for a peer. Do not poll the inbox from a watcher. The result gives the reason (child_settled, child_message, child_update for both, input_pending, no_active_children, timeout), the changes with each finished child's final text, messages, and a compact status line for every child.",
            json!({
                "type": "object",
                "properties": {
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 1800000,
                        "description": "Longest wait in milliseconds; default 600000 (10 minutes), maximum 1800000 (30 minutes)."
                    }
                },
                "additionalProperties": false
            }),
        ),
    ]
}

fn subagent_tool_description(provider: CodingProvider) -> String {
    let inheritance = provider
        .model_catalog()
        .map(|catalog| {
            let models = catalog
                .selectable_models
                .iter()
                .map(|(model, _)| *model)
                .collect::<Vec<_>>()
                .join(", ");
            let efforts = if catalog.effort_levels.is_empty() {
                "provider default".to_string()
            } else {
                catalog.effort_levels.join(", ")
            };
            format!(
                "Available {} model overrides: {models}. Reasoning efforts: {efforts}.",
                catalog.backend
            )
        })
        .unwrap_or_else(|| {
            format!(
                "{} accepts provider-defined model identifiers.",
                provider.catalog_backend()
            )
        });
    format!(
        "Delegate a concrete, bounded task in a new isolated child session. Existing task names, \
         conversation context, goals and work are never repurposed. Use followup_task to continue \
         an existing task. Omit provider, model, \
         and reasoning_effort to inherit the parent. {inheritance} All catalog-backed subagent \
         choices are also available explicitly: {}",
        subagent_model_override_description()
    )
}

fn subagent_model_override_description() -> String {
    CodingProvider::CATALOG_PROVIDERS
        .into_iter()
        .filter_map(|provider| {
            provider.model_catalog().map(|catalog| {
                let models = catalog
                    .selectable_models
                    .iter()
                    .map(|(model, label)| format!("{model} ({label})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{}: {models}", provider.catalog_backend())
            })
        })
        .collect::<Vec<_>>()
        .join("; ")
}

pub(crate) fn validate_subagent_overrides(
    provider: CodingProvider,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<()> {
    let Some(catalog) = provider.model_catalog() else {
        return Ok(());
    };
    if let Some(model) = model
        && !catalog.supports_model(model)
    {
        let allowed = catalog
            .selectable_models
            .iter()
            .map(|(model, _)| *model)
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "unsupported {} subagent model `{model}`; available models: {allowed}",
            catalog.backend
        );
    }
    if let Some(effort) = effort
        && !catalog.effort_levels.is_empty()
        && !catalog.supports_effort(effort)
    {
        bail!(
            "unsupported {} subagent reasoning effort `{effort}`; available efforts: {}",
            catalog.backend,
            catalog.effort_levels.join(", ")
        );
    }
    Ok(())
}

pub(crate) async fn ensure_provider_can_spawn(
    launch: &LaunchSession,
    provider: CodingProvider,
    model: Option<&str>,
) -> Result<()> {
    // Login and quota can change after launch. Admission must use the same
    // refreshed authority as get_provider_capabilities, not the startup snapshot.
    #[cfg(not(test))]
    let capabilities = crate::provider_usage::refresh_provider_capability_usage(
        &launch.capabilities.provider_capabilities,
    )
    .await;
    #[cfg(test)]
    let capabilities = launch.capabilities.provider_capabilities.clone();
    let capability = capabilities
        .iter()
        .find(|capability| capability.provider == provider)
        .with_context(|| {
            format!(
                "{} provider capability is unknown on this host; call get_provider_capabilities before spawning",
                provider.label()
            )
        })?;
    anyhow::ensure!(
        crate::provider_usage::provider_model_can_spawn(capability, model),
        "{} cannot spawn on this host: {}",
        provider.label(),
        capability
            .usage
            .as_ref()
            .filter(|usage| { usage.availability == crate::ProviderUsageAvailability::Exhausted })
            .and_then(|usage| usage.detail.as_deref())
            .or(capability.auth_detail.as_deref())
            .unwrap_or("no authenticated subscription, API key, or configured endpoint")
    );
    Ok(())
}

fn effective_worker_effort(
    launch: &LaunchSession,
    requested_effort: Option<String>,
) -> Option<String> {
    requested_effort
        .or_else(|| {
            // The only opt-in preset assigns workers low effort. Without a policy,
            // retain the existing inheritance from the root launch.
            launch.team_policy.as_ref().map(|_| "low".to_string())
        })
        .or_else(|| launch.effort.clone())
        .or_else(|| default_effort_for_cross_provider_peer(launch.provider))
}

/// Which tools an agent surface advertises.
///
/// One builder reads this, so a surface is a set of flags rather than a second
/// hand-written list. `for_child` is the whole definition of how a child
/// differs from its director: exactly the three documented exceptions below,
/// and everything else follows the director automatically.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolSurface {
    /// Collaboration tools: spawning, messaging and settling child agents.
    pub subagents: bool,
    /// Consultation with other models. A child may not fan out consultation:
    /// fan-out of work is cheap, fan-out of spend the director cannot see is not.
    pub consultation: bool,
    pub shared_work: bool,
    pub web_search: bool,
    /// Interactive prompting of the human. A child reports back to its parent
    /// instead: sixty children must not interrogate one person.
    pub human_prompt: bool,
    /// The user's desktop seat through computer_use (desktop windows and
    /// screenshots, input that reaches the user's focus). A child's
    /// computer_use is confined to its own private display unless explicitly granted.
    pub desktop: bool,
    /// Parent steering and watcher lifecycle. A child managing the parent
    /// watcher set or yield on its behalf is a deadlock.
    pub parent_control: bool,
    /// Yielding on watchers is opt-in even for the director.
    pub watcher_yield: bool,
}

impl ToolSurface {
    /// Director defaults, before a session opts in to watcher yielding.
    pub fn director() -> Self {
        Self {
            subagents: true,
            consultation: true,
            shared_work: true,
            web_search: true,
            human_prompt: true,
            desktop: true,
            parent_control: true,
            watcher_yield: false,
        }
    }

    /// A child gets the director surface minus the documented exceptions.
    /// Anything else the director gains reaches children too.
    pub fn for_child(self) -> Self {
        Self {
            consultation: false,
            human_prompt: false,
            desktop: false,
            parent_control: false,
            watcher_yield: false,
            ..self
        }
    }
}

pub fn agent_tool_specs(provider: CodingProvider) -> Vec<Value> {
    agent_tool_specs_for_surface(provider, ToolSurface::director(), None)
}

/// The child surface: the same builder with the director surface minus the
/// documented exceptions. Callers that know they are building a child surface
/// use this rather than repeating the flags.
pub fn agent_tool_specs_for_child(
    provider: CodingProvider,
    director: ToolSurface,
    team_policy: Option<&crate::TeamPolicy>,
) -> Vec<Value> {
    agent_tool_specs_for_surface(provider, director.for_child(), team_policy)
}

pub fn agent_tool_specs_with_subagents(
    provider: CodingProvider,
    subagents_enabled: bool,
) -> Vec<Value> {
    agent_tool_specs_for_surface(
        provider,
        ToolSurface {
            subagents: subagents_enabled,
            ..ToolSurface::director()
        },
        None,
    )
}

pub fn agent_tool_specs_with_team_policy(
    provider: CodingProvider,
    subagents_enabled: bool,
    team_policy: Option<&crate::TeamPolicy>,
) -> Vec<Value> {
    agent_tool_specs_for_surface(
        provider,
        ToolSurface {
            subagents: subagents_enabled,
            ..ToolSurface::director()
        },
        team_policy,
    )
}

pub fn agent_tool_specs_with_capabilities(
    provider: CodingProvider,
    subagents_enabled: bool,
    shared_work_enabled: bool,
    team_policy: Option<&crate::TeamPolicy>,
) -> Vec<Value> {
    agent_tool_specs_for_surface(
        provider,
        ToolSurface {
            subagents: subagents_enabled,
            shared_work: shared_work_enabled,
            ..ToolSurface::director()
        },
        team_policy,
    )
}

pub fn agent_tool_specs_with_capabilities_and_consultation(
    provider: CodingProvider,
    subagents_enabled: bool,
    shared_work_enabled: bool,
    team_policy: Option<&crate::TeamPolicy>,
    consultation_enabled: bool,
    desktop_enabled: bool,
    watcher_yield_enabled: bool,
) -> Vec<Value> {
    agent_tool_specs_for_surface(
        provider,
        ToolSurface {
            subagents: subagents_enabled,
            shared_work: shared_work_enabled,
            consultation: consultation_enabled,
            desktop: desktop_enabled,
            watcher_yield: watcher_yield_enabled,
            // Search is added by the runtime when it has a search service, so
            // this surface never carries it implicitly.
            web_search: false,
            ..ToolSurface::director()
        },
        team_policy,
    )
}

const SUB_AGENT_COMPUTER_USE: &str = "Sub-agent computer use, confined to a private headless GPU display; the user's desktop, windows and seat are refused. Requires Full Access or approval. launch (argv, optional env, cwd, x11=true for X11-only apps, wait, width/height on first start) starts your own display on demand, reused for your session and torn down with it; attach_display with a display_id from your parent shares its display instead (detaching kills only your apps). list_windows needs display=private and returns pd: window ids; observe, screenshot (display=private scope=desktop, or scope=window), click, set_value, type_text, key, pointer_click, pointer_move (relative dx, dy; exact relative motion when the app locks the pointer), scroll and drag all take a pd: window_id; screenshots take cursor=true to draw the pointer; pointer x,y are private display pixels (coordinate_space=window for window-relative). Acting on a consequential control (send, pay, delete, publish, security, credentials) is refused until the human has confirmed that exact action through your parent and you pass confirmed=true.";

/// The one builder. Every surface, director or child, comes from here.
pub fn agent_tool_specs_for_surface(
    provider: CodingProvider,
    surface: ToolSurface,
    team_policy: Option<&crate::TeamPolicy>,
) -> Vec<Value> {
    let update_plan_item_schema = json!({
        "type": "object",
        "properties": {
            "id": {
                "type": "string",
                "format": "uuid",
                "description": "Existing item UUID copied exactly from get_plan. Omit for new items; never invent labels."
            },
            "content": {
                "type": "string",
                "minLength": 1,
                "maxLength": crate::session::MAX_PLAN_ITEM_CONTENT_CHARS,
                "description": "Concise plan step, at most 500 characters."
            },
            "status": {
                "type": "string",
                "enum": ["pending", "in_progress", "blocked", "awaiting_review", "completed"]
            }
        },
        "required": ["content", "status"],
        "additionalProperties": false
    });
    let update_plan_items_schema = json!({
        "type": "array",
        "maxItems": crate::session::MAX_PLAN_ITEMS,
        "items": update_plan_item_schema
    });
    let update_plan_schema = json!({
        "type": "object",
        "properties": {
            "explanation": { "type": "string" },
            "plan": update_plan_items_schema,
            "expected_revision": { "type": "integer", "minimum": 0 }
        },
        "required": ["plan"],
        "additionalProperties": false
    });
    let mut specs = vec![
        tool(
            "computer_use",
            "Native desktop access, including sensitive screen contents; requires Full Access or approval. Query capabilities first: it reports the platform backend (Linux AT-SPI2, macOS AXUIElement, Windows UI Automation), the window backend, permissions, capture scopes and limitations. Operations: list_windows (on Linux also compositor-listed windows without an accessibility tree, e.g. games or Unreal, marked accessible=false with compositor geometry/workspace/pid), bounded observe (optional since diff, optional screenshot=true with screenshot_scope), explicit screenshots (scope=desktop, or scope=window with window_id where supported), semantic click and set_value, and input injection where the backend supports it: type_text (text), key (keys like cmd+s or a bare modifier; hold_ms holds it, e.g. w for 2000 ms), pointer_click (element_id+observation_id or x,y; button, count), scroll (dx, dy), drag (from_x, from_y, to_x, to_y), pointer_move (Linux: relative mouse motion dx, dy for mouse-look, optional steps, duration_ms and hold_keys held during the motion). x,y are desktop screenshot pixels unless coordinate_space=window, which targets pixels of the latest scope=window screenshot of that window. Injection focuses the target window (a focus change; restore_focus=true hands focus back afterwards). Prefer semantic click/set_value for element targeting; element-targeted pointer ops fail with a clear error when the window origin cannot be determined. Actions require window_id, element_id and the latest observation_id; inspect returned state to verify effects. Acting on a consequential control (send, pay, delete, publish, security, credentials) is refused until the human has confirmed that exact action and you pass confirmed=true. No coordinate/clipboard fallback. Linux private display (prefer it for testing apps and games): launch (argv, optional env, cwd, x11=true for X11-only apps, wait seconds, width/height on first start) runs the app on a session-owned headless GPU display that is started on demand, reused, and torn down with the session; list_windows with display=private returns pd: window ids; every op then works on those ids (screenshot display=private scope=desktop for the whole display, or scope=window), and its input never touches the user's seat, pointer or focused window. Pointer x,y are private display pixels (coordinate_space=window for window-relative); pointer_move takes relative dx, dy, which reach games that lock the pointer as exact relative motion; type_text accepts any Unicode; screenshots take cursor=true to draw the pointer. start_display/stop_display control the display explicitly, and its display_id lets a sub-agent attach_display to share it; capabilities.private_display reports availability, GPU acceleration and limitations.",
            json!({
                "type": "object",
                "properties": {
                    "op": {"type": "string", "enum": ["capabilities", "list_windows", "observe", "screenshot", "click", "set_value", "type_text", "key", "pointer_click", "pointer_move", "scroll", "drag", "launch", "start_display", "stop_display", "attach_display"]},
                    "display_id": {"type": "string", "description": "attach_display: the display_id another session's private display reports (share a parent's display)."},
                    "display": {"type": "string", "enum": ["desktop", "private"], "description": "Target the user's desktop (default) or this session's private display; pd: window ids imply private."},
                    "argv": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 256, "description": "launch: program and arguments, run on the private display."},
                    "env": {"type": "object", "additionalProperties": {"type": "string"}},
                    "cwd": {"type": "string"},
                    "x11": {"type": "boolean", "description": "launch: provide an X11 DISPLAY through xwayland-satellite."},
                    "detached": {"type": "boolean", "description": "launch: do not kill the app at teardown (it still loses the display)."},
                    "wait": {"type": "number", "minimum": 0, "maximum": 10, "description": "launch: seconds to wait for the app's first window (default 5)."},
                    "width": {"type": "integer", "minimum": 64, "maximum": 8192},
                    "height": {"type": "integer", "minimum": 64, "maximum": 8192},
                    "keys": {"type": "string", "maxLength": 64},
                    "x": {"type": "number"}, "y": {"type": "number"},
                    "button": {"type": "string", "enum": ["left", "right", "middle"]},
                    "count": {"type": "integer", "minimum": 1, "maximum": 2},
                    "dx": {"type": "number"}, "dy": {"type": "number"},
                    "coordinate_space": {"type": "string", "enum": ["desktop", "window"], "description": "Space of x,y and drag points: desktop screenshot pixels (default) or pixels of the latest scope=window screenshot of window_id."},
                    "hold_ms": {"type": "integer", "minimum": 0, "maximum": 10000, "description": "key: hold the key down this long before releasing."},
                    "cursor": {"type": "boolean", "description": "screenshot on the private display: draw the pointer (the app's cursor, or a crosshair)."},
                    "steps": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "pointer_move: number of relative motion events."},
                    "duration_ms": {"type": "integer", "minimum": 0, "maximum": 10000, "description": "pointer_move: spread the motion over this duration."},
                    "hold_keys": {"type": "string", "maxLength": 64, "description": "pointer_move: key combination held during the motion, e.g. w or shift+w."},
                    "restore_focus": {"type": "boolean", "description": "After injecting, give focus back to the previously focused window."},
                    "from_x": {"type": "number"}, "from_y": {"type": "number"},
                    "to_x": {"type": "number"}, "to_y": {"type": "number"},
                    "window_id": {"type": "string"},
                    "element_id": {"type": "string"},
                    "observation_id": {"type": "string"},
                    "since": {"type": "string"},
                    "max_nodes": {"type": "integer", "minimum": 1, "maximum": 1000},
                    "screenshot": {"type": "boolean"},
                    "scope": {"type": "string", "enum": ["desktop", "window"]},
                    "screenshot_scope": {"type": "string", "enum": ["desktop", "window"]},
                    "text": {"type": "string", "maxLength": 16384},
                    "confirmed": {"type": "boolean", "description": "Set only after the human confirmed this exact consequential action."}
                },
                "required": ["op"], "additionalProperties": false
            }),
        ),
        tool(
            "list_files",
            "List one workspace directory without following symlinks.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "default": "." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 2000 }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "read_file",
            "Read a bounded line range from a UTF-8 workspace file. Continue with next_line when truncated.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "minLength": 1 },
                    "offset_line": { "type": "integer", "minimum": 1, "default": 1 },
                    "limit_lines": { "type": "integer", "minimum": 1, "maximum": 20000, "default": 2000 },
                    "max_bytes": { "type": "integer", "minimum": 1, "maximum": RUNTIME_MAX_FILE_BYTES }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        ),
        tool(
            "search_files",
            "Search workspace text, backed by the same engine ripgrep uses, so prefer this over shelling out to grep: it needs no external executable, the pattern is a regex unless `literal` is set, results are gitignore-aware, and pages are bounded and resumable with next_offset.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "minLength": 1 },
                    "path": { "type": "string", "default": "." },
                    "literal": { "type": "boolean", "default": false },
                    "case_sensitive": { "type": "boolean", "default": true },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 2000, "default": 200 }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        ),
        tool(
            "watch",
            "Be woken when something stops: a background command exits, a shell you already started with exec exits, or child agents settle. Give exactly one of `command`, `session_id`, or `agents`. A command watch runs the command in the background; a session_id watch attaches to a running exec shell (pass the session_id exec returned) without taking it over, so stopping the watch leaves the shell running. Either process watch wakes you once, when the process exits, with its exit code and the tail of its output; output before that stays in the process capture. An agent watch names child sessions: the default is notify_on=attention, which reports a child that is ALIVE and waiting on the parent (idle after finishing its assignment, or blocked on an approval), while notify_on=exit means the child was stopped or failed - so exit does NOT report a child that finished successfully and parked, and a batch of successful children would never wake you. aggregate=all (the default) waits for every named agent, aggregate=any for the first. One event per watch, and then the watch is done; stopping a watch also notifies. Requires shell approval or Full Access; runs until stopped, session exit, or 24 hours. A command that watches an artifact (a file, a ref, a port, a log) cannot see the process producing it die: to wait on a worker, watch the agent with `agents`, and to wait on a shell, watch its session_id. Use list_watchers and stop_watcher to manage watchers.",
            json!({
                "type": "object", "properties": {
                    "command": {"type": "string", "minLength": 1, "description": "A command to run in the background, reported when it exits."},
                    "session_id": {"type": "string", "format": "uuid", "description": "The session_id of a running exec shell, reported when it exits."},
                    "agents": {"type": "array", "items": {"type": "string", "format": "uuid"}, "minItems": 1, "description": "Child agent session ids to watch, settled when they reach the life notify_on names."},
                    "aggregate": {"type": "string", "enum": ["all", "any"], "default": "all", "description": "all: every named agent must settle. any: the first one does."},
                    "label": {"type": "string", "minLength": 1, "maxLength": 100},
                    "workdir": {"type": "string", "description": "Working directory for `command`."},
                    "notify_on": {"type": "string", "enum": ["attention", "exit"], "description": "Agent watches only. attention (default): alive and waiting on the parent. exit: stopped or failed."}
                }, "required": ["label"], "additionalProperties": false
            }),
        ),
        tool(
            "list_watchers",
            "List this session's background watchers and whether they are running. Pass watch_ids to get those watchers' results (output, exit code, errors); without it only their status is listed.",
            json!({
                "type": "object",
                "properties": {
                    "watch_ids": {
                        "type": "array",
                        "items": { "type": "string", "format": "uuid" },
                        "description": "Watchers whose results to return."
                    }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "await_watchers",
            "Yield until a watcher reports progress, when every remaining step is blocked on watchers you already started. Only call this after finishing all other actionable work: name the watchers you are blocked on and say why nothing else can proceed. Your turn ends once this returns, so write any reply the human is waiting for before calling it. It does not pause, complete, or otherwise change any goal, and it does not stop any watcher. The next watcher update, human prompt, or explicit team wake resumes you automatically. Ordinary queued team reports are recorded without starting a turn. If none of the named watchers is still running you get `not_waiting` back and should keep working. A wait also ends when the last named watcher stops running, when every agent a named watcher watches is gone, or after a long silence, which returns the watch ids, how long each has been silent, and what its subjects are doing now. Waiting on a worker means watching the agent, not an artifact it touches: a watch over a file, a ref, a port, or a log cannot see its producer die, so it cannot end the wait when the producer does.",
            json!({
                "type": "object",
                "properties": {
                    "watch_ids": {
                        "type": "array",
                        "items": {"type": "string", "format": "uuid"},
                        "minItems": 1,
                        "description": "Watchers the remaining work depends on."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Why no other work is actionable right now."
                    }
                },
                "required": ["watch_ids", "reason"], "additionalProperties": false
            }),
        ),
        tool(
            "stop_watcher",
            "Stop a background watcher. For a command launched by watch, also stop its process tree. For an attached exec session, stop monitoring only: the shell keeps running; use exec with session_id and terminate=true to stop it.",
            json!({
                "type": "object", "properties": {"watch_id": {"type": "string", "format": "uuid"}},
                "required": ["watch_id"], "additionalProperties": false
            }),
        ),
        tool(
            "list_workflows",
            "List active trusted extension workflows across embedded Blu/Lua/Luau, Python, IPython, JavaScript, and TypeScript runtimes. Sources are never exposed; use extension_id and name with run_workflow.",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
        tool(
            "run_workflow",
            "Run one active trusted extension workflow through Borg's durable workflow boundary. The selected runtime is declared by the extension and may be embedded Blu/Lua/Luau, Python, IPython, JavaScript, or TypeScript. External runtimes are supervised user processes, not sandboxes; approval and the session permission mode still apply. Use a fresh workflow_id UUID for a new execution; repeated IDs are idempotent.",
            json!({
                "type": "object",
                "properties": {
                    "workflow_id": { "type": "string", "format": "uuid" },
                    "extension_id": { "type": "string", "minLength": 1, "maxLength": 64 },
                    "name": { "type": "string", "minLength": 1, "maxLength": 128 }
                },
                "required": ["workflow_id", "extension_id", "name"],
                "additionalProperties": false
            }),
        ),
        tool(
            "list_blu_workflows",
            "Compatibility alias: list active trusted Blu extension workflows. Use list_workflows for all selectable runtimes.",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
        tool(
            "run_blu_extension",
            "Run one active trusted Blu extension workflow through Borg's durable, capability-gated host APIs. Use a fresh workflow_id UUID for a new execution; repeated IDs are idempotent. The session's permission mode still applies, and workflows cannot grant themselves access.",
            json!({
                "type": "object",
                "properties": {
                    "workflow_id": {
                        "type": "string",
                        "format": "uuid",
                        "description": "Stable idempotency key for this workflow execution."
                    },
                    "extension_id": { "type": "string", "minLength": 1, "maxLength": 64 },
                    "name": { "type": "string", "minLength": 1, "maxLength": 128 }
                },
                "required": ["workflow_id", "extension_id", "name"],
                "additionalProperties": false
            }),
        ),
        tool(
            "query_history",
            "Search this session's canonical lossless journal with lexical/regex/typed filters; all_sessions=true searches every session's journal instead (lexical text only, hits carry their session_id, unindexed sessions reported via search_incomplete). Normal small hits retain event; opaque or oversized hits expose event_preview with event_projected/content_truncated, never a fake canonical event. Defaults omit native_model_message assistant.provider_state. max_payload_bytes bounds aggregate inline previews, snippets and expanded deferred text, excluding fixed metadata. Exact event_id plus expand_payloads returns a full canonical event only when it fits; canonical_lookup_required means the event or payload exceeds the 1 MiB tool cap: use programmatic SessionStore history hit.event/load_payload or payload references, not an impossible larger tool budget. Canonical ids and search_incomplete/window semantics remain authoritative for lookup, not for actor liveness.",
            json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string", "maxLength": crate::session_store::MAX_HISTORY_QUERY_BYTES },
                    "mode": {
                        "type": "string",
                        "enum": ["lexical", "regex"],
                        "default": "lexical"
                    },
                    "prefilter": {
                        "type": "string",
                        "maxLength": crate::session_store::MAX_HISTORY_QUERY_BYTES,
                        "description": "Optional required literal terms used by FTS to narrow regex candidates before matching."
                    },
                    "event_id": { "type": "string", "format": "uuid" },
                    "start_sequence": { "type": "integer", "minimum": 1 },
                    "end_sequence": { "type": "integer", "minimum": 1 },
                    "event_kinds": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "maxItems": 64
                    },
                    "actors": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": ["user", "assistant", "tool", "system"]
                        },
                        "maxItems": 4
                    },
                    "newest_first": { "type": "boolean", "default": false },
                    "case_sensitive": { "type": "boolean", "default": false },
                    "all_sessions": {
                        "type": "boolean",
                        "default": false,
                        "description": "Search every session's journal, not only this one. Lexical text search only."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": crate::session_store::MAX_HISTORY_LIMIT,
                        "default": crate::session_store::DEFAULT_HISTORY_LIMIT
                    },
                    "scan_limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": crate::session_store::MAX_HISTORY_SCAN_LIMIT,
                        "default": crate::session_store::DEFAULT_HISTORY_SCAN_LIMIT
                    },
                    "expand_payloads": { "type": "boolean", "default": false },
                    "max_payload_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": crate::session_store::MAX_HISTORY_PAYLOAD_BYTES,
                        "default": crate::session_store::DEFAULT_HISTORY_PAYLOAD_BYTES
                    }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "history_index",
            "Read a bounded, sequence-cursored feed of normalized canonical history documents. Use it to code a task-specific lexical, vector, graph, or BorgSearch retrieval adapter in the persistent runtime; document ids are locators and must be resolved through query_history before treating a hit as authoritative.",
            json!({
                "type": "object",
                "properties": {
                    "after_sequence": { "type": "integer", "minimum": 0, "default": 0 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 1000 }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "consult_model",
            "Ask another configured model for a second opinion. The caller must choose the complete freeform briefing: include whatever context, excerpts, constraints, and questions the other model needs. The response is returned to the calling model for reconciliation; this does not switch the main session provider.",
            json!({
                "type": "object",
                "properties": {
                    "profile": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 128,
                        "description": "Provider alias or model id, optionally with @EFFORT; examples: claude, gpt, claude-opus-5-5@high, or gpt-6-sol@xhigh."
                    },
                    "prompt": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 200000,
                        "description": "The complete freeform briefing to send to the consultant."
                    }
                },
                "required": ["profile", "prompt"],
                "additionalProperties": false
            }),
        ),
        tool(
            "get_provider_capabilities",
            "Read a fresh host-local, secret-free authentication, usage, and admission snapshot before cross-provider collaboration or consultation. It distinguishes authenticated subscriptions, configured API-key routes, and exhausted usage windows, and lists each connected subscription account with its remaining usage and reset times. Only providers with can_spawn=true can be used; never ask for or expose credentials.",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
        tool(
            "select_provider_account",
            "Switch which connected subscription login a provider uses, after reading what each account has left with get_provider_capabilities. Use it when the active login is exhausted or nearly out and another has capacity. It only selects another login of the same provider: it never changes provider, model, or the API-key billing lane. The selection is host-wide, so every session on this machine uses it from its next turn; a turn already running finishes on the account it started with. Returns the refreshed account list.",
            json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "enum": ["claude", "codex"] },
                    "account": { "type": "string", "minLength": 1, "maxLength": 40, "description": "Connected account name reported by get_provider_capabilities." }
                },
                "required": ["provider", "account"],
                "additionalProperties": false
            }),
        ),
        tool(
            "get_tool_context",
            "Read this agent's explicit assigned/default tool directory and separate tracked shell directory. Does not change any context, runtime, worker or worktree.",
            json!({"type":"object","properties":{},"additionalProperties":false}),
        ),
        tool(
            "get_goal",
            "Get the current durable goal, status, usage, and remaining token budget. Call with {}.",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
        tool(
            "create_goal",
            "Create a durable goal only when get_goal reports no goal or a completed goal. Exact call: {\"objective\":\"concise objective\"}. Add token_budget only when the user explicitly requests a token budget.",
            json!({
                "type": "object",
                "properties": {
                    "objective": { "type": "string", "minLength": 1, "maxLength": 4096 },
                    "token_budget": { "type": "integer", "minimum": 1 }
                },
                "required": ["objective"],
                "additionalProperties": false
            }),
        ),
        tool(
            "update_goal",
            "Mark the current goal complete with {\"status\":\"complete\"}, or blocked with {\"status\":\"blocked\"} only after the same blocker prevents progress for three consecutive goal turns. Reactivate the same unfinished goal with {\"status\":\"active\"} only after explicit human resume authorization and resolution of the blocker. This preserves identity and accounting, cannot override usage/budget limits, and does not approve held gameplay edits.",
            json!({
                "type": "object",
                "properties": {
                    "status": { "type": "string", "enum": ["active", "complete", "blocked"] }
                },
                "required": ["status"],
                "additionalProperties": false
            }),
        ),
        tool(
            "show_image",
            "Show PNG, JPEG, GIF or WebP images to the human as a message in this session's transcript, with an optional caption. Use it whenever a picture says more than text: captures, renders, plots, diagrams, before/after. A subagent's image appears in its own transcript; to put one in front of the director, also attach it to send_message or followup_task. This does not let you see the pixels yourself; use `borg image PATH` for that. Downscale large images to at most 1600 px first.",
            json!({
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "description": "Image files, absolute or relative to the current directory."
                    },
                    "caption": { "type": "string", "description": "Text shown with the images." }
                },
                "required": ["paths"],
                "additionalProperties": false
            }),
        ),
        tool(
            "get_plan",
            "Get the current durable task plan. Call with {} before changing an existing plan.",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
        tool(
            "update_plan",
            "Replace your ordered assigned todo projection with revision checking. Omitted items become unassigned, not deleted. Refresh with get_plan after a conflict. Exact call: {\"explanation\":\"optional\",\"plan\":[{\"id\":\"UUID from get_plan\",\"content\":\"concise step\",\"status\":\"pending\"}]}. Call get_plan first, reuse exact UUIDs for existing items, and omit id for new items. Use at most 100 items and 500 characters per content. Multiple items may be in_progress.",
            update_plan_schema,
        ),
        tool(
            "lsp_release_idle",
            "Release this session's exclusively leased idle language servers (default 60 seconds without analysis; explicit idle_seconds=0 releases immediately). Skips active/queued requests and servers shared with other live sessions. Does not stop the broker or other workers' tools.",
            json!({"type":"object", "properties":{"idle_seconds":{"type":"integer","minimum":0,"default":60}},"additionalProperties":false}),
        ),
        tool(
            "lsp_status",
            "List Borg's supported and currently active session language servers.",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
        tool(
            "lsp_diagnostics",
            "Read current language-server diagnostics for a source file. Trusted sessions may use an absolute path in another local project; starts the matching server lazily.",
            lsp_path_schema(),
        ),
        tool(
            "lsp_workspace_diagnostics",
            "Read diagnostics for every document in each active language-server workspace in one call. Optionally provide any supported source path to initialize its language server; trusted sessions may use an absolute path in another local project.",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Optional representative source file. Omit it to query already-active language-server workspaces."
                    }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "lsp_hover",
            "Read language-server hover/type information at a one-based source position. Trusted sessions may use an absolute path in another local project.",
            lsp_position_schema(),
        ),
        tool(
            "lsp_definition",
            "Find the definition at a one-based source position. Trusted sessions may use an absolute path in another local project.",
            lsp_position_schema(),
        ),
        tool(
            "lsp_references",
            "Find references, including the declaration, at a one-based source position. Trusted sessions may use an absolute path in another local project.",
            lsp_position_schema(),
        ),
        tool(
            "lsp_document_symbols",
            "List language-server symbols in a source file. Trusted sessions may use an absolute path in another local project.",
            lsp_path_schema(),
        ),
        tool(
            "lsp_workspace_symbols",
            "Search symbols across active language-server workspaces.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "maxLength": 512 }
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        ),
    ];
    specs.push(crate::model_context::tool_spec());
    #[cfg(unix)]
    for (name, description, schema) in [
        crate::lane_tools::lane_job_spec(),
        crate::lane_tools::lane_service_spec(),
    ] {
        specs.push(tool(name, description, schema));
    }
    if surface.web_search {
        specs.push(web_search_tool_spec());
    }
    if surface.subagents && surface.consultation {
        specs.insert(
            1,
            tool(
                "consult_peer",
                "Ask the opposite GPT/Claude model for a private second opinion through its persistent peer thread. The peer keeps its context across calls and the completed response returns only to you for reconciliation. Use this when another viewpoint would materially improve the result; do not ask the human to relay messages, and do not call it reflexively on every turn.",
                json!({
                    "type": "object",
                    "properties": {
                        "prompt": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": 200000,
                            "description": "A concise briefing containing the relevant objective, evidence, constraints, and the exact question for the peer. The peer already remembers prior consultations in its persistent thread."
                        },
                        "profile": {
                            "type": "string",
                            "maxLength": 128,
                            "description": "Optional persistent peer profile such as claude, gpt, claude-opus-5-5@high, or gpt-6-sol@xhigh. Omit to choose the opposite provider automatically."
                        }
                    },
                    "required": ["prompt"],
                    "additionalProperties": false
                }),
            ),
        );
        specs.insert(
            2,
            tool(
                "rotate_peer",
                "Archive the current persistent GPT/Claude peer thread and replace it with a fresh thread. Use this when a different model or reasoning effort is needed; the archived child remains recoverable by its UUID. Optionally provide a concise handoff for the replacement.",
                json!({
                    "type": "object",
                    "properties": {
                        "profile": {
                            "type": "string",
                            "maxLength": 128,
                            "description": "Optional target peer profile such as claude-opus-5-5@max or gpt-6-luna@max. Omit to use the opposite provider default."
                        },
                        "handoff": {
                            "type": "string",
                            "maxLength": 200000,
                            "description": "Optional context to queue as the replacement peer's first prompt."
                        }
                    },
                    "additionalProperties": false
                }),
            ),
        );
    }
    if !surface.consultation {
        specs.retain(|spec| {
            !matches!(
                spec.get("name").and_then(Value::as_str),
                Some("consult_model" | "consult_peer" | "rotate_peer")
            )
        });
    }
    if cfg!(unix) && surface.shared_work {
        specs.push(tool(
            "lane_workspace",
            "Manage local Git worktrees and a shared-work-linked freeze handshake. GC is read-only from MCP; deletion requires a human at the local CLI terminal with journal-confirmed exited owner. Freeze is advisory until the exclusive project lane is acquired; first create/claim shared_work and communicate with affected agents.",
            json!({"type":"object", "properties": {
                "op":{"type":"string","enum":["create","list","gc","budget","target_status","freeze_preview","freeze","freeze_status","ack","land","unfreeze","abort"]},
                "project":{"type":"string"}, "root":{"type":"string"}, "task":{"type":"string"},
                "shared_cargo":{"type":"boolean"}, "force":{"type":"boolean"}, "cap_gib":{"type":"integer","minimum":1},
                "globs":{"type":"array","items":{"type":"string"}},
                "work_id":{"type":"string","format":"uuid"}, "freeze_id":{"type":"string","format":"uuid"},
                "reason":{"type":"string"}, "note":{"type":"string"}, "deadline_secs":{"type":"integer","minimum":1,"maximum":86400}
            },"required":["op","project"],"additionalProperties":false}),
        ));
    }
    specs.push(tool("request_secret",
        "Ask the human for a provider API key in a masked private input. Required provider is a built-in API lane (openai, anthropic, openrouter, vercel, opencode-go, kimi, glm, qwen) or an existing custom provider ID. Borg saves it directly to that provider's owner-only local credential slot; you receive status only, never the key. This does not switch billing or model. Do not ask for passwords, bank/card PINs, CVVs or payment details: have the user complete those in the original app. Never ask the human to paste secrets into chat.",
        json!({"type":"object","properties":{"provider":{"type":"string"},"reason":{"type":"string"},"timeout_seconds":{"type":"integer","minimum":1,"maximum":3600}},"required":["provider","reason"],"additionalProperties":false})));
    specs.extend(crate::self_service::tool_specs());
    if surface.shared_work {
        specs.extend(shared_work_tool_specs());
    }
    if surface.subagents {
        let mut subagent_specs = subagent_tool_specs(provider);
        if let Some(policy) = team_policy {
            let metadata = serde_json::to_string(policy)
                .unwrap_or_else(|_| "autonomous team policy enabled".to_string());
            if let Some(spawn) = subagent_specs
                .iter_mut()
                .find(|spec| spec["name"] == "spawn_agent")
                && let Some(description) = spawn["description"].as_str()
            {
                spawn["description"] = Value::String(format!(
                    "{description} Effective autonomous-team policy: {metadata}"
                ));
            }
        }
        specs.extend(subagent_specs);
    }
    // Exception: interactive prompting of the human. These tools stop for a
    // person to decide; a child reports to its parent instead, or sixty
    // children interrogate one human.
    if !surface.human_prompt {
        specs.retain(|spec| {
            spec["name"] != "update_agent_settings" && spec["name"] != "request_secret"
        });
    }
    // Exception: the user's desktop. A child's computer_use drives only its
    // own private display (or one it attaches to); the dispatcher enforces it.
    if !surface.desktop
        && let Some(spec) = specs.iter_mut().find(|spec| spec["name"] == "computer_use")
    {
        spec["description"] = Value::String(SUB_AGENT_COMPUTER_USE.to_string());
        spec["inputSchema"]["properties"]["display"]["enum"] = json!(["private"]);
        if let Some(properties) = spec["inputSchema"]["properties"].as_object_mut() {
            properties.remove("restore_focus");
        }
    }
    // Exception: the parent yield, steering and watcher lifecycle. A child
    // holding the parent yield on its behalf is a deadlock.
    if !surface.parent_control {
        specs.retain(|spec| {
            !matches!(
                spec["name"].as_str(),
                Some("watch" | "list_watchers" | "await_watchers" | "stop_watcher")
            )
        });
    }
    if !surface.watcher_yield {
        specs.retain(|spec| spec["name"] != "await_watchers");
    }
    add_action_metadata(&mut specs);
    specs
}

fn web_search_tool_spec() -> Value {
    tool(
        "web_search",
        "Search the public web through Borg's host-configured providers. Auto mode may query Exa, Firecrawl, Parallel, and Brave concurrently and return a deduplicated federated result; credentials never belong in tool input. Optional backend picks one provider for this call (auto, exa, firecrawl, parallel, brave, or exa-mcp, the keyless route); a keyed backend whose key is not configured on the host fails rather than falling back. Omit it to use the user's [search] backend setting or the host default. Results include source URLs, snippets, and publication metadata; use URLs as provenance and do not treat snippets as authoritative page contents.",
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": borg_search::MAX_QUERY_CHARS
                },
                "max_results": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": borg_search::MAX_RESULTS,
                    "default": borg_search::DEFAULT_RESULTS
                },
                "include_domains": {
                    "type": "array",
                    "maxItems": borg_search::MAX_DOMAIN_FILTERS,
                    "items": { "type": "string", "minLength": 1, "maxLength": borg_search::MAX_DOMAIN_CHARS }
                },
                "exclude_domains": {
                    "type": "array",
                    "maxItems": borg_search::MAX_DOMAIN_FILTERS,
                    "items": { "type": "string", "minLength": 1, "maxLength": borg_search::MAX_DOMAIN_CHARS }
                },
                "backend": {
                    "type": "string",
                    "enum": ["auto", "exa", "firecrawl", "parallel", "brave", "exa-mcp", "exa_mcp", "keyless"]
                }
            },
            "required": ["query"],
            "additionalProperties": false
        }),
    )
}

fn shared_work_tool_specs() -> Vec<Value> {
    let idempotency_key = || {
        json!({
            "type": "string",
            "minLength": 1,
            "maxLength": 256,
            "description": "Caller-stable key. Exact retries return the original event; conflicting reuse is rejected."
        })
    };
    vec![
        tool(
            "list_shared_work",
            "Read current shared todos with item revisions and assignments, plus compatible durable work/review events.",
            json!({
                "type": "object",
                "properties": {
                    "offset": { "type": "integer", "minimum": 0 },
                    "expected_revision": { "type": "integer", "minimum": 0 },
                    "after_sequence": { "type": "integer", "minimum": 0 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000 }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "create_shared_work",
            "Create one shared todo. Returns id (the work ID), work, and event_id (the journal event ID). Set assignee to self or a participant UUID; omit only for intentionally unassigned work.",
            json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string", "minLength": 1 },
                    "detail": { "type": "string" },
                    "assignee": { "type": ["string", "null"] },
                    "status": { "type": "string", "enum": ["pending","in_progress","blocked","awaiting_review","completed"] },
                    "position": { "type": "integer" },
                    "parent_id": { "type": "string", "format": "uuid" },
                    "blocked_reason": { "type": "string" },
                    "idempotency_key": idempotency_key()
                },
                "required": ["title", "idempotency_key"],
                "additionalProperties": false
            }),
        ),
        tool(
            "assign_shared_work",
            "Assign or intentionally unassign a shared todo using its observed assignment ID.",
            json!({
                "type":"object", "properties": {
                    "work_id":{"type":"string","format":"uuid"}, "assignee":{"type":["string","null"]},
                    "expected_assignment_id":{"type":["string","null"],"format":"uuid"}, "idempotency_key":idempotency_key()
                }, "required":["work_id","assignee","expected_assignment_id","idempotency_key"], "additionalProperties":false
            }),
        ),
        tool(
            "update_shared_work",
            "Update shared todo metadata/status with its observed item revision. Assignment uses assign_shared_work.",
            json!({
                "type":"object", "properties": {
                    "work_id":{"type":"string","format":"uuid"}, "expected_revision":{"type":"string","format":"uuid"},
                    "patch":{"type":"object","properties":{
                        "title":{"type":"string"}, "detail":{"type":["string","null"]},
                        "status":{"type":"string","enum":["pending","in_progress","blocked","awaiting_review","completed"]},
                        "parent_id":{"type":["string","null"],"format":"uuid"},"blocked_reason":{"type":["string","null"]}
                    },"additionalProperties":false}, "idempotency_key":idempotency_key()
                }, "required":["work_id","expected_revision","patch","idempotency_key"], "additionalProperties":false
            }),
        ),
        tool(
            "claim_shared_work",
            "Atomically claim a work item as this agent using the claim event ID currently observed, or null when unclaimed.",
            json!({
                "type": "object",
                "properties": {
                    "work_id": { "type": "string", "format": "uuid" },
                    "expected_claim_id": { "type": "string", "format": "uuid" },
                    "idempotency_key": idempotency_key()
                },
                "required": ["work_id", "idempotency_key"],
                "additionalProperties": false
            }),
        ),
        tool(
            "declare_work_dependency",
            "Declare that one existing work item depends on another existing work item.",
            json!({
                "type": "object",
                "properties": {
                    "work_id": { "type": "string", "format": "uuid" },
                    "depends_on_work_id": { "type": "string", "format": "uuid" },
                    "idempotency_key": idempotency_key()
                },
                "required": ["work_id", "depends_on_work_id", "idempotency_key"],
                "additionalProperties": false
            }),
        ),
        tool(
            "publish_workspace_artifact",
            "Publish a durable artifact reference, optionally attached to a shared work item.",
            json!({
                "type": "object",
                "properties": {
                    "work_id": { "type": "string", "format": "uuid" },
                    "name": { "type": "string", "minLength": 1 },
                    "media_type": { "type": "string" },
                    "uri": { "type": "string", "minLength": 1 },
                    "content_hash": { "type": "string" },
                    "idempotency_key": idempotency_key()
                },
                "required": ["name", "uri", "idempotency_key"],
                "additionalProperties": false
            }),
        ),
        tool(
            "record_workspace_decision",
            "Record a durable workspace decision and optional rationale.",
            json!({
                "type": "object",
                "properties": {
                    "subject": { "type": "string", "minLength": 1 },
                    "outcome": { "type": "string", "minLength": 1 },
                    "rationale": { "type": "string" },
                    "idempotency_key": idempotency_key()
                },
                "required": ["subject", "outcome", "idempotency_key"],
                "additionalProperties": false
            }),
        ),
        tool(
            "request_work_review",
            "Request review of a shared work item, optionally from one workspace participant.",
            json!({
                "type": "object",
                "properties": {
                    "work_id": { "type": "string", "format": "uuid" },
                    "requested_reviewer_id": { "type": "string", "format": "uuid" },
                    "instructions": { "type": "string" },
                    "idempotency_key": idempotency_key()
                },
                "required": ["work_id", "idempotency_key"],
                "additionalProperties": false
            }),
        ),
        tool(
            "record_work_review",
            "Record this participant's durable verdict for a shared work item.",
            json!({
                "type": "object",
                "properties": {
                    "work_id": { "type": "string", "format": "uuid" },
                    "verdict": { "type": "string", "minLength": 1 },
                    "detail": { "type": "string" },
                    "idempotency_key": idempotency_key()
                },
                "required": ["work_id", "verdict", "idempotency_key"],
                "additionalProperties": false
            }),
        ),
        tool(
            "add_workspace_reference",
            "Add a durable named reference to the workspace.",
            json!({
                "type": "object",
                "properties": {
                    "label": { "type": "string", "minLength": 1 },
                    "target": { "type": "string", "minLength": 1 },
                    "idempotency_key": idempotency_key()
                },
                "required": ["label", "target", "idempotency_key"],
                "additionalProperties": false
            }),
        ),
        tool(
            "record_workspace_provenance",
            "Attach durable source provenance to a workspace subject.",
            json!({
                "type": "object",
                "properties": {
                    "subject_id": { "type": "string", "format": "uuid" },
                    "source_kind": { "type": "string", "minLength": 1 },
                    "source_id": { "type": "string", "minLength": 1 },
                    "detail": { "type": "string" },
                    "idempotency_key": idempotency_key()
                },
                "required": ["subject_id", "source_kind", "source_id", "idempotency_key"],
                "additionalProperties": false
            }),
        ),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistentRuntimeArgs {
    runtime: Option<String>,
    code: String,
    timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeReadFileArgs {
    path: String,
    offset_line: Option<usize>,
    limit_lines: Option<usize>,
    max_bytes: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeSearchFilesArgs {
    pattern: String,
    path: Option<String>,
    literal: Option<bool>,
    case_sensitive: Option<bool>,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeListFilesArgs {
    path: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeWriteFileArgs {
    path: String,
    content: String,
    overwrite: Option<bool>,
    create_parent_dirs: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeExecCommandArgs {
    cmd: String,
    workdir: Option<String>,
    yield_time_ms: Option<u64>,
    max_output_tokens: Option<usize>,
    timeout_ms: Option<u64>,
}

/// `command` is accepted as a spelling of `cmd`.
///
/// The schema says `cmd`, and a model that reaches for the English word
/// instead was rejected with serde's `unknown field` message and the whole
/// call failed, for a near-miss whose intent is unambiguous. Aliasing it keeps
/// the call working; `deny_unknown_fields` still catches genuine typos.
fn parse_exec_args(arguments: Value) -> Result<RuntimeExecArgs> {
    // The received keys are named because the caller cannot otherwise see what
    // arrived: a rejected call reported only the mismatch, which left a
    // malformed request indistinguishable from a harness that mangled a good
    // one.
    let received = arguments
        .as_object()
        .map(|fields| {
            let mut keys: Vec<&str> = fields.keys().map(String::as_str).collect();
            keys.sort_unstable();
            keys.join(", ")
        })
        .unwrap_or_else(|| "a non-object value".to_string());
    let mut args: RuntimeExecArgs = serde_json::from_value(arguments).map_err(|error| {
        anyhow::anyhow!(
            "invalid exec arguments ({error}). Received fields: {received}. \
             Accepted fields are `cmd` (or `command`), `session_id`, `chars`, `terminate`, \
             `workdir`, `yield_time_ms`, `max_output_tokens` and `timeout_ms`."
        )
    })?;
    if args.cmd.is_none() && args.session_id.is_none() {
        args.cmd = args.presentation_command();
    }
    Ok(args)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeExecArgs {
    /// Every tool schema advertises `action` first, so a model that is unsure
    /// what to call it puts the command itself here; `description` is the same
    /// field under a spelling some providers use. Both used to be rejected as
    /// unknown fields, and an `action` holding the command still failed for
    /// having no `cmd`, which was most of the flakiness this tool showed.
    /// Denying genuine typos is worth keeping, so these are absorbed and read
    /// by `presentation_command` rather than the strict check removed.
    #[serde(default)]
    action: Option<serde_json::Value>,
    #[serde(default)]
    description: Option<serde_json::Value>,
    #[serde(alias = "command")]
    cmd: Option<String>,
    session_id: Option<Uuid>,
    chars: Option<String>,
    terminate: Option<bool>,
    workdir: Option<String>,
    yield_time_ms: Option<u64>,
    max_output_tokens: Option<usize>,
    timeout_ms: Option<u64>,
}

impl RuntimeExecArgs {
    /// The command a model wrote into the presentation field instead of `cmd`.
    ///
    /// `workdir`, `yield_time_ms`, `max_output_tokens` and `timeout_ms` mean
    /// nothing on an interact call, so a request carrying one of them was meant
    /// to start a command and the text beside it is that command. Without one
    /// of them the field is just a summary - `run tests` is not a command - and
    /// the explicit error stands.
    fn presentation_command(&self) -> Option<String> {
        if self.workdir.is_none()
            && self.yield_time_ms.is_none()
            && self.max_output_tokens.is_none()
            && self.timeout_ms.is_none()
        {
            return None;
        }
        [self.action.as_ref(), self.description.as_ref()]
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .map(str::trim)
            .find(|text| !text.is_empty())
            .map(str::to_string)
    }
}

#[cfg(test)]
mod exec_args_tests {
    use super::*;

    #[test]
    fn policy_flags_accept_booleans_and_boolean_strings() {
        use serde_json::json;
        assert!(!super::policy_flag(None, "blocking").unwrap());
        assert!(super::policy_flag(Some(json!(true)), "blocking").unwrap());
        assert!(!super::policy_flag(Some(json!(false)), "async").unwrap());
        // Routed tools without a provider-side schema send strings.
        assert!(super::policy_flag(Some(json!("true")), "blocking").unwrap());
        assert!(super::policy_flag(Some(json!("TRUE")), "async").unwrap());
        assert!(!super::policy_flag(Some(json!("false")), "blocking").unwrap());
        let err = super::policy_flag(Some(json!("yes")), "blocking").unwrap_err();
        assert!(err.to_string().contains("blocking must be a boolean"));
        assert!(super::policy_flag(Some(json!(1)), "async").is_err());
    }

    /// A model reaching for `command` instead of `cmd` failed the whole call
    /// with serde's `unknown field` text. The intent is unambiguous, so the
    /// spelling is accepted instead.
    #[test]
    fn exec_accepts_command_as_a_spelling_of_cmd() {
        let args = parse_exec_args(serde_json::json!({
            "command": "echo hi",
            "yield_time_ms": 100,
        }))
        .expect("`command` is a near miss for `cmd`, not a typo to reject");
        assert_eq!(args.cmd.as_deref(), Some("echo hi"));
        assert_eq!(args.yield_time_ms, Some(100));
    }

    /// A model can write the command into the schema's presentation field and
    /// still set `workdir` and `yield_time_ms`, leaving `cmd` unset, and the
    /// call then failed although the intent was plain: 50 rejections in one
    /// observed session, each costing a round-trip on a large context.
    #[test]
    fn exec_adopts_a_command_written_into_the_presentation_field() {
        let args = parse_exec_args(serde_json::json!({
            "action": "cd /repo && rg -n toplevel compiler/native.grl",
            "workdir": "/repo",
            "yield_time_ms": 1000,
            "max_output_tokens": 400,
        }))
        .expect("start-only arguments prove a command was intended");
        assert_eq!(
            args.cmd.as_deref(),
            Some("cd /repo && rg -n toplevel compiler/native.grl")
        );
    }

    /// The same field holding only a summary is not a command, and a call with
    /// nothing else to start keeps the error that says what is missing.
    #[test]
    fn exec_does_not_run_a_bare_summary_as_a_command() {
        let args =
            parse_exec_args(serde_json::json!({"action": "run tests"})).expect("still parses");
        assert!(args.cmd.is_none());
    }

    /// The schema advertises a presentation field the runtime never reads, and
    /// it arrives under both spellings. A call formed exactly as the schema
    /// describes must not fail.
    /// A first-class capability is only useful if the generic tool can see that
    /// it has one, and refuses to shadow it: the schema is what makes those
    /// calls correct.
    /// The generic tool is the only route to everything that is not first-class,
    /// so the four ways it can be called each have to land somewhere sensible.
    /// The rules are separated from execution precisely so this can be checked
    /// without standing up a session.
    #[tokio::test]
    async fn a_capability_call_resolves_to_exactly_one_intent() {
        let specs = agent_tool_specs_with_capabilities_and_consultation(
            CodingProvider::Codex,
            true,
            false,
            None,
            false,
            false,
            false,
        );

        // A model that does not know what exists here asks.
        let search = json!({ "search": "history" });
        assert_eq!(
            classify_capability_call(&search, &specs),
            CapabilityInvocation::Search {
                query: "history",
                limit: 10
            }
        );
        let search = json!({ "search": "history", "limit": 3 });
        assert_eq!(
            classify_capability_call(&search, &specs),
            CapabilityInvocation::Search {
                query: "history",
                limit: 3
            }
        );
        // A limit the model made up is clamped rather than trusted.
        let search = json!({ "search": "history", "limit": 9999 });
        assert_eq!(
            classify_capability_call(&search, &specs),
            CapabilityInvocation::Search {
                query: "history",
                limit: 50
            }
        );

        // Neither a name nor a search is not interpretable.
        let empty = json!({});
        assert_eq!(
            classify_capability_call(&empty, &specs),
            CapabilityInvocation::MissingName
        );

        // A promoted name is refused rather than shadowed, and the caller says
        // which tool to use instead.
        let promoted = json!({ "name": "get_plan" });
        assert_eq!(
            classify_capability_call(&promoted, &specs),
            CapabilityInvocation::HasItsOwnTool("get_plan")
        );
        let promoted = json!({ "name": "query_history" });
        assert_eq!(
            classify_capability_call(&promoted, &specs),
            CapabilityInvocation::HasItsOwnTool("query_history")
        );

        // An unknown name is a miss to correct, not an error to shrug at.
        let unknown = json!({ "name": "definitely_not_here" });
        assert_eq!(
            classify_capability_call(&unknown, &specs),
            CapabilityInvocation::Unknown {
                name: "definitely_not_here"
            }
        );

        // An ordinary capability forwards, carrying its own arguments. This is
        // the whole point of the tool, so it is checked against the real
        // capability inventory rather than a stand-in.
        let with_arguments = json!({ "name": "history_index", "arguments": { "limit": 5 } });
        let forwarded = classify_capability_call(&with_arguments, &specs);
        match forwarded {
            CapabilityInvocation::Forward { name, arguments } => {
                assert_eq!(name, "history_index");
                assert_eq!(arguments, json!({ "limit": 5 }));
            }
            other => panic!("expected a forward, got {other:?}"),
        }
        // No arguments is a call with none, not a malformed one.
        let bare = json!({ "name": "history_index" });
        assert!(matches!(
            classify_capability_call(&bare, &specs),
            CapabilityInvocation::Forward { arguments, .. } if arguments == json!({})
        ));
    }

    #[test]
    fn first_class_capabilities_are_the_ones_with_schemas_of_their_own() {
        let catalog = agent_tool_specs_with_capabilities_and_consultation(
            CodingProvider::Codex,
            true,
            false,
            None,
            false,
            false,
            false,
        );
        let promoted = promoted_specs(&catalog);
        let names: Vec<&str> = promoted
            .iter()
            .filter_map(|spec| spec.get("name").and_then(serde_json::Value::as_str))
            .collect();

        // Every promoted name must be a real capability with its own schema, or
        // the curated surface advertises a tool that does not exist.
        for name in promoted_capability_tools() {
            assert!(names.contains(&name), "{name} has no schema on this host");
            assert!(is_promoted_capability(name), "{name}");
        }
        assert!(
            names.contains(&"capability"),
            "the escape hatch needs a schema"
        );
        // Native models cannot discover an omitted tool's schema through the
        // capability escape hatch. Spawn/wait are the delegation lifecycle the
        // prompt instructs them to use.
        for name in ["spawn_agent", "wait_agent"] {
            assert!(names.contains(&name), "native surface must expose {name}");
        }
        let spawn = promoted
            .iter()
            .find(|spec| spec["name"] == "spawn_agent")
            .expect("spawn_agent schema");
        assert_eq!(
            spawn["inputSchema"]["required"],
            json!(["task_name", "message"])
        );
        let wait = promoted
            .iter()
            .find(|spec| spec["name"] == "wait_agent")
            .expect("wait_agent schema");
        assert!(
            wait["inputSchema"]["properties"]
                .get("timeout_ms")
                .is_some(),
            "wait_agent must expose its blocking timeout"
        );
        assert!(!is_promoted_capability("history_index"));
        assert!(!is_promoted_capability("capability"));
        // A name may be claimed once only, or the model sees two schemas for it.
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            names.len(),
            "duplicate schema name: {names:?}"
        );
    }

    #[test]
    fn exec_absorbs_the_presentation_field_under_either_spelling() {
        for key in ["action", "description"] {
            let args = parse_exec_args(serde_json::json!({
                "cmd": "echo hi",
                key: "check something",
            }))
            .unwrap_or_else(|error| panic!("{key} must be ignored: {error}"));
            assert_eq!(args.cmd.as_deref(), Some("echo hi"), "{key}");
        }
    }

    /// A genuine typo must still fail, and the error must name both what was
    /// accepted and what actually arrived - without the received keys a
    /// malformed call is indistinguishable from a mangled good one.
    #[test]
    fn exec_rejects_an_unknown_field_and_names_what_arrived() {
        let error = parse_exec_args(serde_json::json!({ "cmnd": "echo hi" }))
            .expect_err("an unknown field is still an error");
        let message = error.to_string();
        assert!(message.contains("Accepted fields are"), "{message}");
        assert!(message.contains("`cmd`"), "{message}");
        assert!(
            message.contains("cmnd"),
            "must name what arrived: {message}"
        );
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeWriteStdinArgs {
    session_id: Uuid,
    chars: Option<String>,
    yield_time_ms: Option<u64>,
    max_output_tokens: Option<usize>,
    terminate: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeEditFileArgs {
    path: String,
    old_text: String,
    new_text: String,
    replace_all: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeBorgToolArgs {
    name: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeMcpCallArgs {
    name: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryIndexArgs {
    after_sequence: Option<u64>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

const DEFAULT_INSTANCE_LIMIT: usize = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInstancesArgs {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    host_id: Option<Uuid>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    include_stale: bool,
    /// Only instances reachable on their control socket right now.
    #[serde(default)]
    live: bool,
    /// Only instances whose owning process is still alive, reachable or not.
    #[serde(default)]
    running: bool,
    /// Only instances launched against this working directory.
    #[serde(default)]
    cwd: Option<String>,
    /// Include local instances already reaped as exited.
    #[serde(default)]
    include_exited: bool,
}

/// Remote entries absent from the directory for this long after the newest
/// sync are hidden unless `include_stale` is set.
const STALE_INSTANCE_GRACE: chrono::Duration = chrono::Duration::minutes(10);

fn instance_matches_query(instance: &crate::workspace::AgentInstance, query: &str) -> bool {
    let query = query.to_ascii_lowercase();
    instance
        .participant
        .display_name
        .to_ascii_lowercase()
        .contains(&query)
        || instance.participant.id.to_string().starts_with(&query)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebSearchArgs {
    query: String,
    max_results: Option<usize>,
    include_domains: Option<Vec<String>>,
    exclude_domains: Option<Vec<String>>,
    backend: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunBluExtensionArgs {
    workflow_id: Uuid,
    extension_id: String,
    name: String,
}

/// The concrete execution behind a workflow tool call, resolved from the
/// extension snapshot before approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct WorkflowInvocationDescription {
    pub extension_id: String,
    pub name: String,
    pub runtime: crate::WorkflowRuntime,
    /// Entrypoint and working directory relative to the session root when
    /// they live inside it.
    pub entrypoint: PathBuf,
    pub working_directory: PathBuf,
    /// The shell command an external runtime runs: program, manifest
    /// arguments, then the entrypoint. `None` for the embedded Blu VM.
    pub command: Option<String>,
    pub artifact_hash: String,
}

impl WorkflowInvocationDescription {
    pub fn detail(&self) -> String {
        let mut detail = format!(
            "{}:{} · {} runtime · entrypoint {} · cwd {}",
            self.extension_id,
            self.name,
            self.runtime.label(),
            self.entrypoint.display(),
            self.working_directory.display()
        );
        match &self.command {
            Some(command) => {
                detail.push_str("\nRuns: ");
                detail.push_str(command);
            }
            None => detail.push_str("\nRuns inside the embedded Blu VM; no external process"),
        }
        let hash_prefix = &self.artifact_hash[..self.artifact_hash.len().min(16)];
        detail.push_str(&format!("\nartifact sha256 {hash_prefix}"));
        detail
    }
}

pub(crate) fn describe_workflow_definition(
    workflow: &crate::BluWorkflowDefinition,
    root: &Path,
) -> WorkflowInvocationDescription {
    let relative = |path: &Path| {
        path.strip_prefix(root)
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let command = (!workflow.runtime.is_embedded()).then(|| {
        let program = workflow
            .command
            .clone()
            .unwrap_or_else(|| workflow.runtime.default_command().to_string());
        std::iter::once(program)
            .chain(workflow.args.iter().cloned())
            .chain(std::iter::once(
                workflow.entrypoint.to_string_lossy().into_owned(),
            ))
            .map(|part| crate::blu_workflow::shell_quote(&part))
            .collect::<Vec<_>>()
            .join(" ")
    });
    WorkflowInvocationDescription {
        extension_id: workflow.extension_id.clone(),
        name: workflow.name.clone(),
        runtime: workflow.runtime,
        entrypoint: relative(&workflow.entrypoint),
        working_directory: relative(&workflow.working_directory),
        command,
        artifact_hash: crate::blu_workflow::runtime_artifact_hash(workflow),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunWorkflowArgs {
    workflow_id: Uuid,
    extension_id: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConsultModelArgs {
    profile: String,
    prompt: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConsultPeerArgs {
    prompt: String,
    #[serde(default)]
    profile: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RotatePeerArgs {
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    handoff: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateGoalArgs {
    objective: String,
    token_budget: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateGoalArgs {
    status: ModelGoalStatus,
}

#[derive(Deserialize)]
struct UpdatePlanArgs {
    #[serde(default)]
    #[allow(dead_code)]
    explanation: Option<String>,
    #[serde(alias = "steps", alias = "items", alias = "todos", alias = "todo_list")]
    plan: Vec<TodoItemUpdate>,
    #[serde(default)]
    expected_revision: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LspPathArgs {
    path: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LspWorkspaceDiagnosticsArgs {
    #[serde(default)]
    path: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LspPositionArgs {
    path: PathBuf,
    line: u32,
    character: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LspWorkspaceSymbolArgs {
    query: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListSharedWorkArgs {
    after_sequence: Option<u64>,
    limit: Option<usize>,
    offset: Option<usize>,
    expected_revision: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSharedWorkArgs {
    title: String,
    detail: Option<String>,
    idempotency_key: String,
    assignee: Option<String>,
    status: Option<crate::WorkStatus>,
    position: Option<i64>,
    parent_id: Option<Uuid>,
    blocked_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimSharedWorkArgs {
    work_id: Uuid,
    expected_claim_id: Option<Uuid>,
    idempotency_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AssignSharedWorkArgs {
    work_id: Uuid,
    assignee: Option<String>,
    expected_assignment_id: Option<Uuid>,
    idempotency_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateSharedWorkArgs {
    work_id: Uuid,
    expected_revision: Uuid,
    patch: crate::WorkPatch,
    idempotency_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeclareWorkDependencyArgs {
    work_id: Uuid,
    depends_on_work_id: Uuid,
    idempotency_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishWorkspaceArtifactArgs {
    work_id: Option<Uuid>,
    name: String,
    media_type: Option<String>,
    uri: String,
    content_hash: Option<String>,
    idempotency_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordWorkspaceDecisionArgs {
    subject: String,
    outcome: String,
    rationale: Option<String>,
    idempotency_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestWorkReviewArgs {
    work_id: Uuid,
    requested_reviewer_id: Option<Uuid>,
    instructions: Option<String>,
    idempotency_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordWorkReviewArgs {
    work_id: Uuid,
    verdict: String,
    detail: Option<String>,
    idempotency_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddWorkspaceReferenceArgs {
    label: String,
    target: String,
    idempotency_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordWorkspaceProvenanceArgs {
    subject_id: Uuid,
    source_kind: String,
    source_id: String,
    detail: Option<String>,
    idempotency_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnAgentArgs {
    task_name: String,
    message: String,
    provider: Option<CodingProvider>,
    model: Option<String>,
    reasoning_effort: Option<String>,
    fast: Option<bool>,
    ultrafast: Option<bool>,
    #[serde(default)]
    desktop: bool,
    cwd: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListAgentsArgs {
    path_prefix: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigureAgentArgs {
    target: String,
    provider: Option<CodingProvider>,
    model: Option<String>,
    effort: Option<String>,
    fast: Option<bool>,
    ultrafast: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageStatusArgs {
    message_id: Uuid,
    reply_after_sequence: Option<u64>,
    #[serde(default)]
    include_message: bool,
    text_offset_chars: Option<usize>,
    text_limit_chars: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageArgs {
    #[serde(default)]
    delivery: Option<PromptDelivery>,
    #[serde(default)]
    wake: bool,
    target: String,
    message: String,
    #[serde(default)]
    mentions: Vec<StructuredMention>,
    #[serde(default)]
    reply_to_message_id: Option<Uuid>,
    /// Sender-local image files. These paths are read once, here, under the
    /// sender's own authority; what travels is captured bytes.
    #[serde(default)]
    attachments: Vec<PathBuf>,
}

impl MessageArgs {
    fn options(&self) -> TeamMessageOptions {
        TeamMessageOptions {
            delivery: self.delivery,
            mentions: self.mentions.clone(),
            reply_to_message_id: self.reply_to_message_id,
            attachments: Vec::new(),
            idempotency_key: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BroadcastArgs {
    message: String,
    #[serde(default)]
    delivery: Option<PromptDelivery>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcknowledgeMessagesArgs {
    message_id: Option<Uuid>,
    #[serde(default)]
    message_ids: Vec<Uuid>,
    #[serde(default)]
    all: bool,
    up_to: Option<Uuid>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ListUnreadArgs {
    ack: bool,
    compact: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetArgs {
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitAgentArgs {
    timeout_ms: Option<u64>,
}

impl WaitAgentArgs {
    fn timeout(&self) -> Duration {
        self.timeout_ms
            .map_or(wait::DEFAULT_WAIT, Duration::from_millis)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnqueueRuntimeJobArgs {
    idempotency_key: String,
    kind: String,
    payload: Value,
    due_at: Option<String>,
    max_attempts: Option<u32>,
    goal_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeJobArgs {
    job_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveRuntimeCheckpointArgs {
    job_id: Uuid,
    checkpoint_key: String,
    kind: String,
    state: Value,
    evidence: Value,
}

/// Self-improvement: entries Borg adds to later turns, refined from evidence.
fn harness_tool_spec() -> Value {
    tool(
        "harness",
        "Improve how you work in this project: prompt, memory, skill and subagent entries that Borg adds to your later turns. Read with op list|overview|get; change with create|update|delete; record why with refine (trigger, changes, evidence, outcome); undo recent local changes with rollback. Keep each change small and backed by evidence from this session.",
        json!({
            "type": "object",
            "properties": {
                "op": {"type": "string", "enum": ["list", "overview", "get", "create", "update", "delete", "refine", "rollback", "plan_refinement"]},
                "kind": {"type": "string", "enum": ["prompt", "memory", "skill", "subagent"]},
                "scope": {"type": "string", "enum": ["local", "project"], "default": "local", "description": "local: this session only. project: every session in this project, stored in Borg's home, never in the repository."},
                "id": {"type": "string"},
                "title": {"type": "string"},
                "content": {"type": "string"},
                "trigger": {"type": "string"},
                "changes": {"type": "array", "items": {"type": "string"}},
                "evidence": {"type": "string"},
                "outcome": {"type": "string"},
                "steps": {"type": "integer", "minimum": 1},
                "limit": {"type": "integer", "minimum": 1},
                "path": {"type": "string"},
                "source": {"type": "string"},
                "reference": {"type": "object"},
                "arguments": {"type": "object"},
                "metadata": {"type": "object"}
            },
            "required": ["op"],
            "additionalProperties": false
        }),
    )
}

/// The persistent code runtime, offered to the model beside `exec`.
pub(crate) fn runtime_exec_spec() -> Value {
    tool(
        "runtime_exec",
        "Run code in the session's persistent Python (or Bun JavaScript/TypeScript) runtime: variables, imports, helpers and parsed data survive across calls and turns. `borg` is preloaded: every Borg capability as a call (`borg.send_message(...)`, `borg.tools(\"query\")` to find one), parallel calls via `borg.batch([...])`, `borg.aio` (`await asyncio.gather(...)`), `ThreadPoolExecutor` or JS `Promise.all`, plus `borg.checkpoint(key, state)` / `borg.restore(key)` for durable state, `borg.exec`, `borg.read`, `borg.rlm` subagents and `borg.harness` for evidence-backed refinements of your own prompts, memory and skills with rollback. Trusted user-authority execution, not a sandbox. By default, after ten seconds the call returns a background watch_id without cancelling execution; async: true backgrounds immediately, blocking: true waits until completion. Completion notifies the session; retrieve output/error through list_watchers, wait with await_watchers, or cancel with stop_watcher. Do not repeat backgrounded code.",
        json!({
            "type": "object",
            "properties": {
                "runtime": {
                    "type": "string",
                    "enum": ["python", "javascript", "typescript"],
                    "default": "python"
                },
                "code": {"type": "string", "minLength": 1, "maxLength": 524288},
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": RUNTIME_MAX_COMMAND_TIMEOUT_MS
                }
            },
            "required": ["code"],
            "additionalProperties": false
        }),
    )
}

fn is_autonomy_tool(name: &str) -> bool {
    matches!(
        name,
        "enqueue_runtime_job"
            | "get_runtime_job"
            | "save_runtime_checkpoint"
            | "list_runtime_checkpoints"
    )
}

fn autonomy_tool_specs() -> Vec<Value> {
    vec![
        tool(
            "enqueue_runtime_job",
            "Durably schedule an idempotent provider-neutral runtime job for later execution or verification.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["idempotency_key", "kind", "payload"],
                "properties": {
                    "idempotency_key": {"type": "string", "minLength": 1, "maxLength": 256},
                    "kind": {"type": "string", "minLength": 1, "maxLength": 128},
                    "payload": {"type": "object"},
                    "due_at": {"type": "string", "format": "date-time"},
                    "max_attempts": {"type": "integer", "minimum": 1, "maximum": 32},
                    "goal_id": {"type": "string", "format": "uuid"}
                }
            }),
        ),
        tool(
            "get_runtime_job",
            "Read one durable runtime job owned by this session, including its lease and retry state.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["job_id"],
                "properties": {"job_id": {"type": "string", "format": "uuid"}}
            }),
        ),
        tool(
            "save_runtime_checkpoint",
            "Persist reproducible runtime state and verification evidence for an owned job; repeated keys are idempotent.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["job_id", "checkpoint_key", "kind", "state", "evidence"],
                "properties": {
                    "job_id": {"type": "string", "format": "uuid"},
                    "checkpoint_key": {"type": "string", "minLength": 1, "maxLength": 256},
                    "kind": {"type": "string", "minLength": 1, "maxLength": 128},
                    "state": {"type": "object"},
                    "evidence": {"type": "object"}
                }
            }),
        ),
        tool(
            "list_runtime_checkpoints",
            "List reproducible checkpoints and evidence for an owned runtime job.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["job_id"],
                "properties": {"job_id": {"type": "string", "format": "uuid"}}
            }),
        ),
    ]
}

async fn owned_runtime_job(
    store: &dyn crate::autonomy::AutonomyStore,
    session_id: Uuid,
    job_id: Uuid,
) -> Result<crate::AutonomyJob> {
    let job = store
        .get(job_id)
        .await?
        .with_context(|| format!("unknown runtime job {job_id}"))?;
    anyhow::ensure!(
        job.session_id == Some(session_id),
        "runtime job {job_id} belongs to another session"
    );
    Ok(job)
}

async fn call_autonomy_tool(
    store: &dyn crate::autonomy::AutonomyStore,
    session_id: Uuid,
    name: &str,
    arguments: Value,
) -> Result<Value> {
    match name {
        "enqueue_runtime_job" => {
            let args: EnqueueRuntimeJobArgs = serde_json::from_value(arguments)?;
            let due_at = args
                .due_at
                .as_deref()
                .map(DateTime::parse_from_rfc3339)
                .transpose()
                .context("due_at must be an RFC3339 timestamp")?
                .map(|value| value.with_timezone(&Utc))
                .unwrap_or_else(Utc::now);
            let job = store
                .enqueue(crate::EnqueueAutonomyJob {
                    job_id: None,
                    idempotency_key: args.idempotency_key,
                    kind: args.kind,
                    payload: args.payload,
                    due_at,
                    max_attempts: args.max_attempts.unwrap_or(3).clamp(1, 32),
                    session_id: Some(session_id),
                    goal_id: args.goal_id,
                })
                .await?;
            Ok(serde_json::to_value(job)?)
        }
        "get_runtime_job" => {
            let args: RuntimeJobArgs = serde_json::from_value(arguments)?;
            Ok(serde_json::to_value(
                owned_runtime_job(store, session_id, args.job_id).await?,
            )?)
        }
        "save_runtime_checkpoint" => {
            let args: SaveRuntimeCheckpointArgs = serde_json::from_value(arguments)?;
            let job = owned_runtime_job(store, session_id, args.job_id).await?;
            let checkpoint = store
                .save_checkpoint(crate::SaveAutonomyCheckpoint {
                    checkpoint_id: None,
                    job_id: args.job_id,
                    checkpoint_key: args.checkpoint_key,
                    session_id: Some(session_id),
                    goal_id: job.goal_id,
                    kind: args.kind,
                    state: args.state,
                    evidence: args.evidence,
                    created_at: Utc::now(),
                })
                .await?;
            Ok(serde_json::to_value(checkpoint)?)
        }
        "list_runtime_checkpoints" => {
            let args: RuntimeJobArgs = serde_json::from_value(arguments)?;
            owned_runtime_job(store, session_id, args.job_id).await?;
            Ok(serde_json::to_value(
                store.list_checkpoints(args.job_id).await?,
            )?)
        }
        _ => bail!("unknown autonomous runtime tool `{name}`"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShowImageArgs {
    paths: Vec<String>,
    #[serde(default)]
    caption: Option<String>,
}

/// The file extension for an image the transcript can render, from its bytes.
fn image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("jpg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

fn goal_response(
    response: std::result::Result<crate::SessionGoalToolResponse, String>,
) -> Result<Value> {
    response
        .map_err(anyhow::Error::msg)
        .and_then(|response| serde_json::to_value(response).map_err(Into::into))
}

fn todo_response(
    response: std::result::Result<crate::SessionTodoToolResponse, String>,
) -> Result<Value> {
    response
        .map_err(anyhow::Error::msg)
        .and_then(|response| serde_json::to_value(response).map_err(Into::into))
}

fn add_action_metadata(specs: &mut [Value]) {
    for spec in specs {
        let Some(schema) = spec.get_mut("inputSchema").and_then(Value::as_object_mut) else {
            continue;
        };
        let Some(properties) = schema
            .entry("properties")
            .or_insert_with(|| json!({}))
            .as_object_mut()
        else {
            continue;
        };
        let mut existing = std::mem::take(properties);
        existing.remove("action");
        properties.insert(
            "action".to_string(),
            json!({
                "type": "string",
                "minLength": 1,
                "maxLength": 64,
                "description": "One- or two-word summary for the live UI. Emit this as the first argument field. Presentation metadata only; it does not affect tool execution."
            }),
        );
        properties.insert("blocking".into(), json!({
            "type": "boolean",
            "description": "Wait until completion instead of auto-backgrounding after ten seconds. Cannot be combined with async: true. The user can still manually background the action."
        }));
        properties.insert("async".into(), json!({
            "type": "boolean",
            "description": "Optional execution policy: true detaches immediately; otherwise actions start synchronously and background after ten seconds without cancelling execution (unless blocking: true). Retrieve background results with list_watchers; do not repeat the action."
        }));
        properties.extend(existing);
        if let Some(required) = schema
            .entry("required")
            .or_insert_with(|| json!([]))
            .as_array_mut()
        {
            required.retain(|field| field != "action");
        }
    }
}

fn tool(name: &str, description: &str, input_schema: Value) -> Value {
    json!({ "name": name, "description": description, "inputSchema": input_schema })
}

/// What a shell or file tool call would change, as an approval title and
/// detail. Polling or writing to a process that was already approved is not a
/// new effect.
fn workspace_effect(name: &str, arguments: &Value) -> Option<(&'static str, String)> {
    use crate::native_harness::{MAX_APPROVAL_DETAIL_BYTES, bounded_text};
    let field = |key: &str| {
        arguments
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    match name {
        "exec" | "exec_command" => arguments.get("cmd").and_then(Value::as_str).map(|cmd| {
            (
                "Run command",
                bounded_text(cmd.to_string(), MAX_APPROVAL_DETAIL_BYTES),
            )
        }),
        other
            if (other.starts_with("mcp__") || other.starts_with("mcp_"))
                && other != "mcp__borg__search_documents" =>
        {
            Some((
                "Use external MCP tool",
                bounded_text(format!("{name}: {arguments}"), MAX_APPROVAL_DETAIL_BYTES),
            ))
        }
        "write_file" => Some(("Write file", field("path"))),
        "edit_file" => Some((
            "Edit file",
            format!(
                "{}\n- {}\n+ {}",
                field("path"),
                bounded_text(field("old_text"), MAX_APPROVAL_DETAIL_BYTES / 2),
                bounded_text(field("new_text"), MAX_APPROVAL_DETAIL_BYTES / 2),
            ),
        )),
        _ => None,
    }
}

/// Borg's single shell tool: start a command, or poll, interact with, or
/// terminate one that is still running.
pub(crate) fn exec_tool_spec() -> Value {
    tool(
        "exec",
        "Run a shell command, or poll, interact with, or terminate a running process. Supply exactly one of cmd (start) or session_id (interact). Shell commands may invoke any installed language runtime. Use `borg tools` and `borg call NAME JSON` inside the shell, or the preloaded `borg` object from Python and Bun code (`borg.tools(\"query\")`, `borg.send_message(...)`), for Borg and Blu capabilities. A leading literal `cd DIR` remembers DIR for later commands, so do not repeat `cd DIR &&`. Directory changes later in a command or inside conditionals/subshells are not remembered; the result's `cwd` reports the tracked directory.",
        json!({
            "type": "object",
            "properties": {
                "cmd": { "type": "string", "minLength": 1, "maxLength": 65536 },
                "session_id": { "type": "string", "format": "uuid" },
                "chars": { "type": "string" },
                "terminate": { "type": "boolean", "default": false },
                "workdir": { "type": "string" },
                "yield_time_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 30000
                },
                "max_output_tokens": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 64000
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": RUNTIME_MAX_COMMAND_TIMEOUT_MS
                }
            },
            "additionalProperties": false
        }),
    )
}

/// Capabilities promoted onto the curated surface as tools of their own.
///
/// These are the ones whose *use* is not self-evident from their arguments: a
/// goal's lifecycle, a plan's item identity and status vocabulary, the
/// addressing rules for another agent, spawning and settling a child, and
/// which of history's several retrieval modes answers which question. A schema
/// carries that; a name passed as a string cannot, because by then the guidance
/// is gone.
///
/// The schemas are the catalog's own, taken by name rather than rewritten here.
/// A second copy of a description is a second thing to forget to update, and
/// these are descriptions the runtime already depends on.
pub(crate) fn promoted_capability_tools() -> [&'static str; 16] {
    [
        "show_image",
        "get_goal",
        "create_goal",
        "update_goal",
        "get_plan",
        "update_plan",
        "list_agents",
        "spawn_agent",
        "scout",
        "send_message",
        "followup_task",
        "wait_agent",
        "query_history",
        "search_files",
        "computer_use",
        "context",
    ]
}

/// True when `name` is promoted onto the curated surface.
///
/// The generic tool refuses these rather than duplicating them: reaching a
/// promoted capability through `capability` would quietly drop the schema
/// guidance that makes the call correct.
pub(crate) fn is_promoted_capability(name: &str) -> bool {
    promoted_capability_tools().contains(&name)
}

/// The promoted capabilities' own specs, plus the escape hatch that reaches
/// everything else. Sourced from the live catalog, so a newly configured
/// capability appears here without a second list to keep in step.
pub(crate) fn promoted_specs(specs: &[Value]) -> Vec<Value> {
    let mut promoted: Vec<Value> = specs
        .iter()
        .filter(|spec| {
            spec.get("name")
                .and_then(Value::as_str)
                .is_some_and(is_promoted_capability)
        })
        .cloned()
        .collect();
    promoted.extend(capability_tool_specs());
    promoted
}

/// Test both code interfaces against the authoritative catalogs, never a
/// second handwritten allowlist that could drift as tools are added.
#[cfg(test)]
pub(crate) fn all_tool_specs_for_tests() -> Vec<Value> {
    let mut specs = agent_tool_specs_for_surface(
        CodingProvider::Claude,
        ToolSurface {
            watcher_yield: true,
            ..ToolSurface::director()
        },
        None,
    );
    specs.extend(crate::native_harness::builtin_tool_specs());
    specs.extend(autonomy_tool_specs());
    specs.extend([harness_tool_spec(), exec_tool_spec(), runtime_exec_spec()]);
    let mut names = std::collections::HashSet::new();
    specs.retain(|spec| {
        spec.get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| names.insert(name.to_owned()))
    });
    specs
}

pub(crate) fn capability_tool_specs() -> Vec<Value> {
    vec![tool(
        "capability",
        "Invoke any other Borg, Blu, plugin, history, workflow or extension capability by name, including everything no other tool covers. Pass `search` instead of `name` to see what this host provides and what each one is for - a bare list of names is not enough to choose from, so search before guessing. A name that already has its own tool is refused here, with a pointer to that tool.",
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "minLength": 1 },
                "arguments": { "type": "object" },
                "search": { "type": "string", "minLength": 1 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
            },
            "additionalProperties": false
        }),
    )]
}

/// Decide what a `capability` call is asking for, without touching a session.
///
/// Free-standing so the rules can be checked directly: refuse a name that has a
/// tool of its own, clamp a limit the model invented, and treat an unknown name
/// as a miss to correct rather than an error to shrug at.
/// A capability reached through the generic passthrough lost every non-string
/// argument: the number a `wait_agent` timeout needs, the list an
/// `await_watchers` call needs, a boolean filter. Nothing caught it, because
/// direct tool calls keep their types and only this path was affected.
#[test]
fn capability_passthrough_rebinds_stringified_arguments_to_their_declared_types() {
    let schema = json!({
        "name": "await_watchers",
        "inputSchema": {
            "type": "object",
            "properties": {
                "watch_ids": {"type": "array", "items": {"type": "string"}},
                "one_id": {"type": "array", "items": {"type": "string"}},
                "timeout_ms": {"type": "integer"},
                "urgent": {"type": "boolean"},
                "ratio": {"type": "number"},
                "reason": {"type": "string"},
                "either": {"type": ["string", "null"]}
            }
        }
    });
    let arguments = json!({
        "watch_ids": {"0": "a", "1": "b"},
        "one_id": "just-one",
        "timeout_ms": "1500000",
        "urgent": "true",
        "ratio": "0.5",
        // A declared string is left exactly as sent.
        "reason": "1500000",
        // A value that is already the right shape is not touched.
        "already": 5,
        // A string that is not the declared type is left alone, not guessed at.
        "either": "anything",
        "unparseable": "not a number"
    });
    // Production passes the capability's `inputSchema`, which is where the
    // declared types live.
    let restored = restore_declared_types(arguments, schema.get("inputSchema"));
    assert_eq!(restored["watch_ids"], json!(["a", "b"]));
    assert_eq!(restored["one_id"], json!(["just-one"]));
    assert_eq!(restored["timeout_ms"], json!(1_500_000));
    assert_eq!(restored["urgent"], json!(true));
    assert_eq!(restored["ratio"], json!(0.5));
    assert_eq!(restored["reason"], json!("1500000"));
    assert_eq!(restored["already"], json!(5));
    assert_eq!(restored["either"], json!("anything"));
    assert_eq!(
        restored["unparseable"],
        json!("not a number"),
        "an argument the schema does not declare is left exactly as sent"
    );
}

fn classify_capability_call<'a>(arguments: &'a Value, specs: &[Value]) -> CapabilityInvocation<'a> {
    if let Some(query) = arguments.get("search").and_then(Value::as_str) {
        let limit = arguments
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(10)
            .clamp(1, 50) as usize;
        return CapabilityInvocation::Search { query, limit };
    }
    let Some(name) = arguments.get("name").and_then(Value::as_str) else {
        return CapabilityInvocation::MissingName;
    };
    if is_promoted_capability(name) {
        return CapabilityInvocation::HasItsOwnTool(name);
    }
    let known = specs
        .iter()
        .any(|spec| spec.get("name").and_then(Value::as_str) == Some(name));
    if !known {
        return CapabilityInvocation::Unknown { name };
    }
    CapabilityInvocation::Forward {
        name,
        arguments: restore_declared_types(
            arguments
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({})),
            specs
                .iter()
                .find(|spec| spec.get("name").and_then(Value::as_str) == Some(name))
                .and_then(|spec| spec.get("inputSchema").or_else(|| spec.get("input_schema"))),
        ),
    }
}

/// Put back the argument types the capability declared.
///
/// A capability reached through this passthrough arrives with its non-string
/// arguments stringified: `false` as `"false"`, `3` as `"3"`, `["a","b"]` as a
/// map. A direct tool call keeps its types, so the loss is specific to the
/// generic path, and it cost every non-string argument on this host -- the
/// blocking wait primitives included, since `wait_agent` needs a number and
/// `await_watchers` a list.
///
/// The schema is right here, so the declared type is what decides. A value that
/// is already the right shape is left alone, and a string that does not parse
/// as the declared type is left alone too rather than guessed at: this is
/// repair, not interpretation.
fn declared_type_names(declared: &Value) -> Vec<&str> {
    declared
        .get("type")
        .and_then(Value::as_str)
        .map(|name| vec![name])
        .or_else(|| {
            declared
                .get("type")
                .and_then(Value::as_array)
                .map(|types| types.iter().filter_map(Value::as_str).collect())
        })
        .unwrap_or_default()
}

fn restore_declared_types(mut arguments: Value, schema: Option<&Value>) -> Value {
    let Some(properties) = schema
        .and_then(|schema| schema.get("properties"))
        .and_then(Value::as_object)
    else {
        return arguments;
    };
    let Some(entries) = arguments.as_object_mut() else {
        return arguments;
    };
    for (key, declared) in properties {
        // A list of two or more arrived as a map, a list of one as a bare
        // string, and a number or boolean as a quoted one. All three are the
        // same loss, so all three are read back the same way.
        let text = match entries.get(key) {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Object(members)) if declared_type_names(declared).contains(&"array") => {
                // Keys carry the position, so the order the list was sent in is
                // recoverable even though the map itself is key-sorted.
                serde_json::to_string(&Value::Array(members.values().cloned().collect::<Vec<_>>()))
                    .unwrap_or_default()
            }
            _ => continue,
        };
        let types = declared_type_names(declared);
        // An untyped (`any`, `oneOf`) argument that should be structured came
        // back as its JSON text.
        if types.is_empty() {
            if let Some(parsed) = serde_json::from_str::<Value>(&text)
                .ok()
                .filter(|value| value.is_object() || value.is_array())
            {
                entries.insert(key.clone(), parsed);
            }
            continue;
        }
        let repaired = types.iter().find_map(|declared_type| match *declared_type {
            "boolean" => match text.as_str() {
                "true" => Some(json!(true)),
                "false" => Some(json!(false)),
                _ => None,
            },
            "integer" => text.parse::<i64>().ok().map(|n| json!(n)),
            "number" => text.parse::<f64>().ok().map(|n| json!(n)),
            // A list of one came back as a bare string, so a string that is
            // not itself a list is the single member rather than a failure.
            "array" => Some(
                serde_json::from_str::<Value>(&text)
                    .ok()
                    .filter(Value::is_array)
                    .unwrap_or_else(|| Value::Array(vec![Value::String(text.clone())])),
            ),
            "object" => serde_json::from_str::<Value>(&text)
                .ok()
                .filter(Value::is_object),
            _ => None,
        });
        if let Some(repaired) = repaired {
            entries.insert(key.clone(), repaired);
        }
    }
    arguments
}

/// What a `capability` call turns into.
#[derive(Debug, PartialEq)]
enum CapabilityInvocation<'a> {
    /// The model does not know what exists here, and asked.
    Search { query: &'a str, limit: usize },
    /// Neither a name nor a search, so the call cannot be interpreted.
    MissingName,
    /// The name has a tool of its own, and this path would drop its guidance.
    HasItsOwnTool(&'a str),
    /// Nothing on this host answers to that name.
    Unknown { name: &'a str },
    /// An ordinary capability, with its own arguments.
    Forward { name: &'a str, arguments: Value },
}

pub(crate) fn file_mutation_tool_specs() -> Vec<Value> {
    vec![
        tool(
            "write_file",
            "Create or deliberately overwrite a UTF-8 workspace file.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "minLength": 1 },
                    "content": { "type": "string" },
                    "overwrite": { "type": "boolean", "default": false },
                    "create_parent_dirs": { "type": "boolean", "default": true }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        ),
        tool(
            "edit_file",
            "Replace an exact text span in one workspace file; ambiguous matches fail unless replace_all is explicit.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "minLength": 1 },
                    "old_text": { "type": "string", "minLength": 1 },
                    "new_text": { "type": "string" },
                    "replace_all": { "type": "boolean", "default": false }
                },
                "required": ["path", "old_text", "new_text"],
                "additionalProperties": false
            }),
        ),
    ]
}

/// A loop whose continuation hangs on `pgrep -f`: the shell that runs the
/// command carries the pattern in its own command line, so the poll always
/// matches it and the loop never sees the process exit. That is `pgrep -f` in a
/// `while`/`until` condition, or in a loop body that sleeps and breaks or exits
/// on it. A `pgrep -f` before, after or beside a loop runs once and is fine.
fn waits_on_self_matching_pgrep(command: &str) -> bool {
    #[derive(Default)]
    struct Loop {
        has_condition: bool,
        in_body: bool,
        polls: bool,
        exits: bool,
        sleeps: bool,
    }
    let tokens = shell_tokens(command);
    let mut loops: Vec<Loop> = Vec::new();
    let mut command_start = true;
    for (index, token) in tokens.iter().enumerate() {
        let ShellToken::Word {
            text,
            quoted,
            substitutes,
        } = token
        else {
            command_start = true;
            continue;
        };
        let polls = if *substitutes {
            let words = text
                .split(|character: char| {
                    character.is_whitespace() || ";&|()`$!\"".contains(character)
                })
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>();
            (0..words.len()).any(|start| runs_full_pgrep(&words[start..]))
        } else {
            !quoted
                && runs_full_pgrep(
                    &tokens[index..]
                        .iter()
                        .map_while(|token| match token {
                            ShellToken::Word { text, .. } => Some(text.as_str()),
                            ShellToken::Break => None,
                        })
                        .collect::<Vec<_>>(),
                )
        };
        if polls {
            if loops
                .last()
                .is_some_and(|innermost| innermost.has_condition && !innermost.in_body)
            {
                return true;
            }
            loops
                .iter_mut()
                .filter(|open| open.in_body)
                .for_each(|open| open.polls = true);
        }
        if !command_start || *quoted {
            continue;
        }
        command_start = false;
        match text.as_str() {
            "while" | "until" => {
                loops.push(Loop {
                    has_condition: true,
                    ..Loop::default()
                });
                command_start = true;
            }
            "for" | "select" => loops.push(Loop::default()),
            "do" => {
                if let Some(innermost) = loops.last_mut() {
                    innermost.in_body = true;
                }
                command_start = true;
            }
            "done" => {
                if loops
                    .pop()
                    .is_some_and(|closed| closed.polls && closed.exits && closed.sleeps)
                {
                    return true;
                }
            }
            "if" | "then" | "elif" | "else" | "!" | "{" | "time" => command_start = true,
            "break" | "exit" | "return" => loops
                .iter_mut()
                .filter(|open| open.in_body)
                .for_each(|open| open.exits = true),
            "sleep" => loops
                .iter_mut()
                .filter(|open| open.in_body)
                .for_each(|open| open.sleeps = true),
            _ => {}
        }
    }
    false
}

/// Whether `words` starts with a `pgrep` invocation matching full command lines.
fn runs_full_pgrep(words: &[&str]) -> bool {
    words
        .first()
        .is_some_and(|word| word.rsplit('/').next() == Some("pgrep"))
        && words[1..]
            .iter()
            .take_while(|flag| flag.starts_with('-'))
            .any(|flag| *flag == "--full" || (!flag.starts_with("--") && flag.contains('f')))
}

enum ShellToken {
    /// `substitutes`: a double-quoted part holds a live `$(...)` or backtick.
    Word {
        text: String,
        quoted: bool,
        substitutes: bool,
    },
    /// A command separator, pipe or (sub)shell boundary.
    Break,
}

/// Words and separators of a shell command, honouring quotes and comments.
fn shell_tokens(command: &str) -> Vec<ShellToken> {
    fn flush(
        tokens: &mut Vec<ShellToken>,
        word: &mut String,
        quoted: &mut bool,
        substitutes: &mut bool,
    ) {
        if !word.is_empty() || *quoted {
            tokens.push(ShellToken::Word {
                text: std::mem::take(word),
                quoted: std::mem::take(quoted),
                substitutes: std::mem::take(substitutes),
            });
        }
    }
    let mut tokens = Vec::new();
    let (mut word, mut quoted, mut substitutes) = (String::new(), false, false);
    let mut quote = None;
    // Here-documents opened on the current line: their bodies start after its
    // newline and are data, not shell (a `while True:` in an embedded Python
    // script is no loop).
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    let mut characters = command.chars().peekable();
    while let Some(character) = characters.next() {
        match (quote, character) {
            (Some(open), _) if open == character => quote = None,
            (Some('\''), _) => word.push(character),
            (Some(_), '\\') => {
                word.push(character);
                word.extend(characters.next());
            }
            (Some(_), _) => {
                substitutes |= character == '`' || (character == '(' && word.ends_with('$'));
                word.push(character);
            }
            (None, '\\') => word.extend(characters.next().filter(|next| *next != '\n')),
            (None, '\'' | '"') => {
                quote = Some(character);
                quoted = true;
            }
            (None, '#') if word.is_empty() && !quoted => {
                while characters.next_if(|next| *next != '\n').is_some() {}
            }
            (None, '&') if word.ends_with(['<', '>']) || characters.peek() == Some(&'>') => {
                word.push(character)
            }
            (None, '<') if word.is_empty() && characters.peek() == Some(&'<') => {
                characters.next();
                if characters.next_if_eq(&'<').is_some() {
                    // `<<<` is a here-string: an ordinary word follows.
                    word.push_str("<<<");
                } else if let Some(delimiter) = heredoc_delimiter(&mut characters) {
                    heredocs.push(delimiter);
                }
            }
            (None, ';' | '&' | '|' | '(' | ')' | '`' | '\n') => {
                flush(&mut tokens, &mut word, &mut quoted, &mut substitutes);
                tokens.push(ShellToken::Break);
                if character == '\n' {
                    for (delimiter, strip_tabs) in std::mem::take(&mut heredocs) {
                        // Skip the body only when its closing line exists: a `<<`
                        // that was really an arithmetic shift skips nothing.
                        let Some(length) = heredoc_body_length(
                            &characters.clone().collect::<String>(),
                            &delimiter,
                            strip_tabs,
                        ) else {
                            break;
                        };
                        for _ in 0..length {
                            characters.next();
                        }
                    }
                }
            }
            (None, _) if character.is_whitespace() => {
                flush(&mut tokens, &mut word, &mut quoted, &mut substitutes)
            }
            (None, _) => word.push(character),
        }
    }
    flush(&mut tokens, &mut word, &mut quoted, &mut substitutes);
    tokens
}

/// The delimiter after `<<` (and whether `<<-` strips leading tabs), with its
/// quotes removed: `EOF`, `'EOF'`, `"EOF"`, `\EOF`.
fn heredoc_delimiter(
    characters: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Option<(String, bool)> {
    let strip_tabs = characters.next_if_eq(&'-').is_some();
    while characters
        .next_if(|next| *next == ' ' || *next == '\t')
        .is_some()
    {}
    let mut delimiter = String::new();
    let mut open = None;
    while let Some(&next) = characters.peek() {
        match open {
            Some(quote) if next == quote => open = None,
            Some(_) => delimiter.push(next),
            None if next == '\'' || next == '"' => open = Some(next),
            None if next == '\\' => {}
            None if next.is_whitespace() || ";&|()<>".contains(next) => break,
            None => delimiter.push(next),
        }
        characters.next();
    }
    (!delimiter.is_empty()).then_some((delimiter, strip_tabs))
}

/// Characters from the start of `rest` through a here-document's closing
/// line, or `None` when no line closes it.
fn heredoc_body_length(rest: &str, delimiter: &str, strip_tabs: bool) -> Option<usize> {
    let mut length = 0;
    for line in rest.split_inclusive('\n') {
        length += line.chars().count();
        let text = line.strip_suffix('\n').unwrap_or(line);
        let text = if strip_tabs {
            text.trim_start_matches('\t')
        } else {
            text
        };
        if text == delimiter {
            return Some(length);
        }
    }
    None
}

/// Seconds slept by a command that does nothing but sleep, optionally
/// followed by an `echo`: the blind-wait shape, not a pause inside real work.
fn bare_sleep_seconds(command: &str) -> Option<u64> {
    static BARE_SLEEP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^\s*sleep\s+(\d+)([smh]?)\s*(?:(?:;|&&)\s*echo\b[^;&|]*)?;?\s*$")
            .expect("valid sleep pattern")
    });
    let captures = BARE_SLEEP.captures(command)?;
    let amount = captures[1].parse::<u64>().ok()?;
    Some(match &captures[2] {
        "m" => amount.saturating_mul(60),
        "h" => amount.saturating_mul(3600),
        _ => amount,
    })
}

fn lsp_path_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "minLength": 1,
                "description": "Session-relative or absolute source path; trusted sessions may target another local project."
            }
        },
        "required": ["path"],
        "additionalProperties": false
    })
}

fn lsp_position_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "minLength": 1,
                "description": "Session-relative or absolute source path; trusted sessions may target another local project."
            },
            "line": { "type": "integer", "minimum": 1 },
            "character": { "type": "integer", "minimum": 1 }
        },
        "required": ["path", "line", "character"],
        "additionalProperties": false
    })
}

/// A forwarded message becomes the recipient's prompt, so it carries as many
/// images as one prompt does.
pub const MAX_MESSAGE_ATTACHMENTS: usize = crate::MAX_PROMPT_IMAGES;
/// The most a delivered image may weigh: what base64-encodes into 6 MiB, the
/// ceiling of one relay frame and one model tool result. It bounds the bytes
/// that travel, not the file a sender names: a larger image is fitted under it
/// at capture instead of being refused.
pub const MAX_MESSAGE_ATTACHMENT_BYTES: u64 = 6 * 1024 * 1024 / 4 * 3;
/// The largest source file read for fitting, matching the composer's limit.
const MAX_MESSAGE_ATTACHMENT_SOURCE_BYTES: u64 = 50 * 1024 * 1024;

/// PNG and JPEG by signature, never by file extension.
///
/// The extension is a label the sender chose; the leading bytes are what the
/// recipient's model will actually try to decode. Sniffing here also means a
/// renamed executable or a text file cannot ride along as an "image".
fn message_attachment_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else {
        None
    }
}

fn message_attachment_extension(media_type: &str) -> &'static str {
    if media_type == "image/png" {
        "png"
    } else {
        "jpg"
    }
}

fn attachment_blob_path(journal_root: &Path, attachment: &MessageAttachment) -> PathBuf {
    journal_root.join("attachments").join(format!(
        "{}.{}",
        attachment.sha256,
        message_attachment_extension(&attachment.media_type)
    ))
}

/// An image that exceeds `budget` bytes, re-encoded to fit it.
///
/// The original dimensions and a PNG are kept when they fit; otherwise the
/// image is flattened to JPEG, and only if quality alone cannot reach the
/// budget is it scaled down, keeping the aspect ratio. Only an image that
/// cannot be decoded, or that no size reaches the budget, is refused.
pub fn fit_image(bytes: &[u8], budget: usize) -> Result<Vec<u8>> {
    use image::{DynamicImage, ImageDecoder, ImageFormat, imageops::FilterType};
    use std::io::Cursor;

    let mut decoder = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .into_decoder()
        .context("image cannot be decoded")?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder).context("image cannot be decoded")?;
    image.apply_orientation(orientation);
    let mut png = Vec::new();
    if image
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .is_ok()
        && png.len() <= budget
    {
        return Ok(png);
    }
    if image.color().has_alpha() {
        // JPEG has no alpha; composite over white rather than over black.
        let mut rgba = image.to_rgba8();
        for pixel in rgba.pixels_mut() {
            let alpha = u32::from(pixel[3]);
            for channel in &mut pixel.0[..3] {
                *channel = ((u32::from(*channel) * alpha + 255 * (255 - alpha)) / 255) as u8;
            }
        }
        image = DynamicImage::ImageRgba8(rgba);
    }

    let (width, height) = (image.width(), image.height());
    for scale in [1.0, 0.85, 0.7, 0.55, 0.4, 0.3, 0.2, 0.1] {
        let candidate = if scale < 1.0 {
            let width = ((f64::from(width) * scale).round() as u32).max(1);
            let height = ((f64::from(height) * scale).round() as u32).max(1);
            DynamicImage::ImageRgb8(
                image
                    .resize_exact(width, height, FilterType::Lanczos3)
                    .to_rgb8(),
            )
        } else {
            DynamicImage::ImageRgb8(image.to_rgb8())
        };
        for quality in [92, 85] {
            let mut jpeg = Vec::new();
            candidate.write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut Cursor::new(&mut jpeg),
                quality,
            ))?;
            if jpeg.len() <= budget {
                return Ok(jpeg);
            }
        }
    }
    bail!("image cannot be reduced to {budget} bytes")
}

/// Read the sender's files once and keep the bytes.
///
/// Everything downstream works from the returned digests, so this is the only
/// point where a sender-chosen path is ever opened, and it happens under the
/// sender's own authority rather than the recipient's. Copying rather than
/// referencing is also what makes the message survive its source: once these
/// bytes are in the store, deleting the original changes nothing.
async fn capture_message_attachments(
    journal_root: &Path,
    paths: &[PathBuf],
) -> Result<Vec<MessageAttachment>> {
    ensure!(
        paths.len() <= MAX_MESSAGE_ATTACHMENTS,
        "a message carries at most {MAX_MESSAGE_ATTACHMENTS} attachments, got {}",
        paths.len()
    );
    let directory = journal_root.join("attachments");
    tokio::fs::create_dir_all(&directory)
        .await
        .with_context(|| format!("failed to create {}", directory.display()))?;
    let mut captured = Vec::with_capacity(paths.len());
    for path in paths {
        let metadata = tokio::fs::metadata(path)
            .await
            .with_context(|| format!("failed to open attachment {}", path.display()))?;
        ensure!(
            metadata.is_file(),
            "attachment must be a regular file: {}",
            path.display()
        );
        ensure!(
            metadata.len() <= MAX_MESSAGE_ATTACHMENT_SOURCE_BYTES,
            "attachment exceeds {MAX_MESSAGE_ATTACHMENT_SOURCE_BYTES} bytes: {}",
            path.display()
        );
        let mut bytes = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(
            &mut tokio::io::AsyncReadExt::take(
                tokio::fs::File::open(path)
                    .await
                    .with_context(|| format!("failed to read attachment {}", path.display()))?,
                MAX_MESSAGE_ATTACHMENT_SOURCE_BYTES + 1,
            ),
            &mut bytes,
        )
        .await
        .with_context(|| format!("failed to read attachment {}", path.display()))?;
        // Re-check after reading: the metadata above described the file as it
        // was a moment ago, not necessarily as it was read.
        ensure!(
            bytes.len() as u64 <= MAX_MESSAGE_ATTACHMENT_SOURCE_BYTES,
            "attachment exceeds {MAX_MESSAGE_ATTACHMENT_SOURCE_BYTES} bytes: {}",
            path.display()
        );
        let mut media_type = message_attachment_media_type(&bytes)
            .with_context(|| format!("attachment must be PNG or JPEG: {}", path.display()))?;
        // What is delivered, and so what is hashed and verified, is the fitted
        // image; the recipient never sees the original.
        let mut name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        if bytes.len() as u64 > MAX_MESSAGE_ATTACHMENT_BYTES {
            let original = std::mem::take(&mut bytes);
            bytes = tokio::task::spawn_blocking(move || {
                fit_image(&original, MAX_MESSAGE_ATTACHMENT_BYTES as usize)
            })
            .await?
            .with_context(|| format!("attachment {} is too large to send", path.display()))?;
            media_type = message_attachment_media_type(&bytes)
                .context("a fitted image must be PNG or JPEG")?;
            name = path.file_stem().map(|stem| {
                format!(
                    "{}.{}",
                    stem.to_string_lossy(),
                    message_attachment_extension(media_type)
                )
            });
        }
        let sha256 = hex::encode(Sha256::digest(&bytes));
        let attachment = MessageAttachment {
            name: name.unwrap_or_else(|| {
                format!("{sha256}.{}", message_attachment_extension(media_type))
            }),
            media_type: media_type.to_string(),
            byte_len: bytes.len() as u64,
            sha256,
        };
        write_attachment_blob(&attachment_blob_path(journal_root, &attachment), &bytes).await?;
        // The same bytes twice are one image; a relay refuses repeated digests.
        if !captured
            .iter()
            .any(|existing: &MessageAttachment| existing.sha256 == attachment.sha256)
        {
            captured.push(attachment);
        }
    }
    Ok(captured)
}

/// Content-addressed write. A blob that is already there has this digest, so
/// it is already these bytes and rewriting it would only risk tearing a file
/// another message is reading. The temporary name is unique per write and the
/// rename is atomic, so concurrent senders cannot publish a partial blob.
async fn write_attachment_blob(path: &Path, bytes: &[u8]) -> Result<()> {
    if tokio::fs::try_exists(path).await.unwrap_or(false) {
        return Ok(());
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let temporary = parent.join(format!(".{}.tmp", Uuid::new_v4()));
    // The message that names this blob is committed to the journal right
    // after, so the bytes and the directory entry must both be on disk first:
    // otherwise a power cut leaves a durable reference to an image that never
    // landed.
    let mut file = tokio::fs::File::create(&temporary)
        .await
        .with_context(|| format!("failed to write {}", temporary.display()))?;
    file.write_all(bytes)
        .await
        .with_context(|| format!("failed to write {}", temporary.display()))?;
    #[cfg(unix)]
    file.set_permissions(Permissions::from_mode(0o600))
        .await
        .with_context(|| format!("failed to secure {}", temporary.display()))?;
    file.sync_all()
        .await
        .with_context(|| format!("failed to flush {}", temporary.display()))?;
    drop(file);
    tokio::fs::rename(&temporary, path)
        .await
        .with_context(|| format!("failed to publish {}", path.display()))?;
    #[cfg(unix)]
    tokio::fs::File::open(parent)
        .await
        .with_context(|| format!("failed to open {}", parent.display()))?
        .sync_all()
        .await
        .with_context(|| format!("failed to flush {}", parent.display()))?;
    Ok(())
}

/// Reject a reference before its digest names a file or its length is
/// trusted. A relayed reference was written by another machine, and the digest
/// becomes a path component here, so anything but SHA-256 hex is refused
/// rather than sanitised.
pub fn validate_message_attachment(attachment: &MessageAttachment) -> Result<()> {
    ensure!(
        attachment.sha256.len() == 64
            && attachment
                .sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "image digest is not a lowercase SHA-256 hex string"
    );
    ensure!(
        matches!(attachment.media_type.as_str(), "image/png" | "image/jpeg"),
        "image {} has unsupported media type {}",
        attachment.name,
        attachment.media_type
    );
    ensure!(
        attachment.byte_len > 0 && attachment.byte_len <= MAX_MESSAGE_ATTACHMENT_BYTES,
        "image {} declares {} bytes; the limit is {MAX_MESSAGE_ATTACHMENT_BYTES}",
        attachment.name,
        attachment.byte_len
    );
    ensure!(
        attachment.name.len() <= 1024,
        "image name exceeds 1024 bytes"
    );
    Ok(())
}

/// Bytes are the image a reference describes only if length, digest and
/// signature all agree with it.
fn verify_message_attachment_bytes(attachment: &MessageAttachment, bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() as u64 == attachment.byte_len,
        "image {} is {} bytes but the message recorded {}",
        attachment.name,
        bytes.len(),
        attachment.byte_len
    );
    let digest = hex::encode(Sha256::digest(bytes));
    ensure!(
        digest == attachment.sha256,
        "image {} failed integrity verification: expected {}, found {digest}",
        attachment.name,
        attachment.sha256
    );
    ensure!(
        message_attachment_media_type(bytes) == Some(attachment.media_type.as_str()),
        "image {} is not the {} it was declared as",
        attachment.name,
        attachment.media_type
    );
    Ok(())
}

/// Read a captured image back out of this host's store, proven.
///
/// The digest is recomputed on every read instead of being trusted from the
/// journal, because the bytes are about to become pixels in someone's context
/// or leave this machine through the relay. A truncated, swapped or
/// half-written blob has to fail here and take the whole message with it:
/// handing over unverified bytes as if they were the sender's image is
/// precisely the fake delivery this path exists to prevent.
pub async fn load_message_attachment(
    journal_root: &Path,
    attachment: &MessageAttachment,
) -> Result<Vec<u8>> {
    validate_message_attachment(attachment)?;
    let file = tokio::fs::File::open(attachment_blob_path(journal_root, attachment))
        .await
        .with_context(|| {
            format!(
                "image {} ({}) is not in this host's attachment store",
                attachment.name, attachment.sha256
            )
        })?;
    // Bounded, so a swapped or corrupted blob cannot be read into memory
    // whole before its length is found to be wrong.
    let mut bytes = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(
        &mut tokio::io::AsyncReadExt::take(file, MAX_MESSAGE_ATTACHMENT_BYTES + 1),
        &mut bytes,
    )
    .await
    .with_context(|| format!("failed to read image {}", attachment.name))?;
    verify_message_attachment_bytes(attachment, &bytes)?;
    Ok(bytes)
}

/// Materialise bytes another host relayed into this host's store, so the
/// message that references them resolves exactly like a locally captured one.
/// Nothing is written unless the reference and the bytes both verify.
pub async fn store_relayed_message_attachment(
    journal_root: &Path,
    attachment: &MessageAttachment,
    bytes: &[u8],
) -> Result<()> {
    validate_message_attachment(attachment)?;
    verify_message_attachment_bytes(attachment, bytes)?;
    let directory = journal_root.join("attachments");
    tokio::fs::create_dir_all(&directory)
        .await
        .with_context(|| format!("failed to create {}", directory.display()))?;
    write_attachment_blob(&attachment_blob_path(journal_root, attachment), bytes).await
}

/// Turn durable references back into files, proving the bytes on the way out.
async fn resolve_message_attachments(
    journal_root: &Path,
    attachments: &[MessageAttachment],
) -> Result<Vec<PathBuf>> {
    let mut resolved = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        load_message_attachment(journal_root, attachment).await?;
        resolved.push(attachment_blob_path(journal_root, attachment));
    }
    Ok(resolved)
}

/// Resolve the images of a message that is already in the journal.
///
/// Unlike [`resolve_message_attachments`], which gates a send, this never
/// fails: an image whose blob is missing or no longer verifies is left out and
/// named in the returned notes, so the recipient still gets the text and a
/// visible placeholder instead of unverified bytes or nothing at all.
async fn resolve_replayed_message_attachments(
    journal_root: &Path,
    attachments: &[MessageAttachment],
) -> (Vec<PathBuf>, Vec<String>) {
    let mut resolved = Vec::with_capacity(attachments.len());
    let mut unavailable = Vec::new();
    for attachment in attachments {
        match load_message_attachment(journal_root, attachment).await {
            Ok(_) => resolved.push(attachment_blob_path(journal_root, attachment)),
            Err(error) => {
                tracing::warn!(
                    image = %attachment.name,
                    sha256 = %attachment.sha256,
                    error = %format!("{error:#}"),
                    "delivering message without an image that is unavailable on this host"
                );
                unavailable.push(attachment.name.clone());
            }
        }
    }
    (resolved, unavailable)
}

fn with_unavailable_image_notes(mut text: String, unavailable: &[String]) -> String {
    for name in unavailable {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!("[image unavailable: {name}]"));
    }
    text
}

fn message_tool(name: &str, description: &str) -> Value {
    let mut definition = tool(
        name,
        description,
        json!({
            "type": "object",
            "properties": {
                "delivery": { "type": "string", "enum": ["steer", "queue"], "description": "Steer the active turn by default; choose queue for non-urgent input. Does not wake an idle agent." },
                "target": { "type": "string" },
                "message": { "type": "string" },
                "mentions": { "type": "array" },
                "reply_to_message_id": { "type": "string" },
                "attachments": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Local PNG/JPEG paths to forward as images (any number; more than 100 are sent as consecutive messages). Bytes are captured and verified at send time; an image over 4.5 MiB is re-encoded (JPEG, scaled only if needed) so it is delivered rather than refused, and the recipient sees pixels, never your path. A recipient on another enrolled machine gets them through the host relay, which verifies them before admission; if the relay cannot carry them, get_message_status reports the delivery failed rather than sending the text alone."
                }
            },
            "required": ["target", "message"],
            "additionalProperties": false
        }),
    );
    if name != "send_message" {
        definition["inputSchema"]["properties"]
            .as_object_mut()
            .unwrap()
            .remove("delivery");
    }
    if name == "send_message" {
        definition["inputSchema"]["required"] = json!(["target", "message", "wake"]);
        definition["inputSchema"]["properties"]["wake"] = json!({
            "type": "boolean",
            "description": "Choose explicitly: false for an FYI notification; true for a question, approval or task requiring action. Prefer followup_task for requests."
        });
    }
    definition
}

fn target_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "target": { "type": "string" } },
        "required": ["target"],
        "additionalProperties": false
    })
}

fn canonical_task_name(task_name: &str) -> Result<String> {
    let task_name = task_name.trim();
    if task_name.is_empty()
        || task_name.len() > 64
        || !task_name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        bail!("task_name must contain 1-64 lowercase letters, digits, or underscores");
    }
    Ok(format!("/root/{task_name}"))
}

fn canonical_sidecar_task_name(task_name: &str) -> Result<String> {
    let task_name = task_name.trim();
    let task_name = task_name.strip_prefix("/root/").unwrap_or(task_name);
    canonical_task_name(task_name)
}

fn required_message(message: &str) -> Result<String> {
    let message = message.trim();
    if message.is_empty() {
        bail!("subagent message must not be empty");
    }
    Ok(message.to_string())
}

enum RemoteMessageTarget {
    Session(Uuid),
    Participant(Uuid),
}

/// Extract the UUID from `participant:<UUID>`, `session:<UUID>`, a bare UUID,
/// or a `display name (<UUID>)` label. The flag is true only for the explicit
/// `participant:` form.
fn parse_remote_message_target(target: &str) -> Result<(Uuid, bool)> {
    let trimmed = target.trim();
    if let Some(id) = trimmed.strip_prefix("participant:") {
        return Uuid::parse_str(id.trim())
            .map(|id| (id, true))
            .with_context(|| "workspace participant target must be participant:<UUID>");
    }
    let candidate = trimmed.strip_prefix("session:").unwrap_or(trimmed).trim();
    let labelled = trimmed
        .strip_suffix(')')
        .and_then(|inner| inner.rsplit_once('('))
        .map(|(_, id)| id.trim());
    Uuid::parse_str(candidate)
        .or_else(|error| labelled.map_or(Err(error), Uuid::parse_str))
        .map(|id| (id, false))
        .with_context(|| {
            format!(
                "unknown message target {target:?}; use a visible task name, session:<UUID> for \
                 a local session, or participant:<UUID> from list_instances"
            )
        })
}

/// Who a machine-wide broadcast actually reached.
#[derive(Debug, Clone, Default, Serialize)]
pub struct BroadcastReach {
    pub delivered: Vec<Uuid>,
    pub failed: Vec<Uuid>,
    /// Local instances whose control socket did not answer.
    pub skipped_unreachable: usize,
}

fn routed_message_json(routed: RoutedTeamMessage, accepted_field: &str) -> Value {
    let delivery_state = if routed.awaiting_wake {
        "queued_idle"
    } else if routed.dispatched_locally {
        "dispatched"
    } else if routed.relay_pending {
        "relay_pending"
    } else {
        "queued_offline"
    };
    let mut value = match routed.receipt {
        Some(receipt) => json!({
            "message_id": receipt.message_id,
            "workspace_id": receipt.workspace_id,
            "sequence": receipt.sequence,
            "recipient_count": receipt.recipient_ids.len(),
            "recipient_ids": receipt.recipient_ids,
            "delivery_mode": receipt.mode,
            "dispatched_locally": routed.dispatched_locally,
            "relay_pending": routed.relay_pending,
            "delivery_state": delivery_state,
        }),
        None => json!({
            "recipient_count": 1,
            "dispatched_locally": routed.dispatched_locally,
            "relay_pending": routed.relay_pending,
            "delivery_state": delivery_state,
        }),
    };
    value[accepted_field] = Value::Bool(true);
    if routed.awaiting_wake {
        value["note"] = json!(
            "The recipient is idle and was not woken: it reads this only when it is next given work. Use followup_task, or send_message with wake:true, for it to act on this now."
        );
    }
    value
}

fn required_idempotency_key(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        bail!("idempotency_key must not be empty");
    }
    if value.len() > 256 {
        bail!("idempotency_key must be at most 256 bytes");
    }
    Ok(value.to_string())
}

fn required_tool_text(field: &str, value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        bail!("{field} must not be empty");
    }
    Ok(value.to_string())
}

fn optional_tool_text(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

fn attributed_team_message(
    actor: &str,
    reply_target: &str,
    message: &str,
    message_id: Option<Uuid>,
) -> String {
    let correlation = message_id
        .map(|id| {
            format!(
                "Message ID: {id}. When replying, include reply_to_message_id: \"{id}\". \
         Acknowledgement is not a response or task completion.\n\n"
            )
        })
        .unwrap_or_default();
    if reply_target == actor {
        return format!(
            "Team message from {actor}:\n\n{correlation}{message}\n\n\
             ({actor} is another Borg instance, not the human user. In the main thread, address \
             your updates to the user; send replies or acknowledgments to {actor} via \
             send_message with target \"{reply_target}\".)"
        );
    }
    // Every top-level session is /root of its own team, so a bare path from
    // another session reads as the recipient itself.
    format!(
        "Team message from {actor} of another session ({reply_target}):\n\n{correlation}{message}\n\n\
         (This sender is a separate Borg session with its own team tree: not you, your parent, \
         or your children, and not the human user. Team paths are per session, so its {actor} \
         can equal your own. In the main thread, address your updates to the user; send replies \
         or acknowledgments via send_message with target \"{reply_target}\".)"
    )
}

fn child_lock_path(root: &Path, session_id: Uuid) -> PathBuf {
    root.join("subagents").join(format!("{session_id}.lock"))
}

async fn send_prompt(
    entry: &mut SubagentEntry,
    session_id: Uuid,
    message: TeamInboxMessage,
) -> Result<()> {
    let message_id = message.message_id;
    let commands = entry.commands.as_ref().ok_or_else(|| {
        anyhow::anyhow!("subagent {} is still starting", entry.snapshot.task_name)
    })?;
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        commands.send(HostCommand::TeamPrompt {
            session_id,
            message_id,
            text: message.text.clone(),
            attachments: message.attachments.clone(),
            output_schema: None,
            delivery: message.delivery,
            wake: message.wake,
        }),
    )
    .await;
    match result {
        Ok(Ok(())) => Ok(()),
        result => {
            entry.inbox.push(message);
            if result.is_err() {
                bail!(
                    "subagent command channel is full: message {message_id} is already queued; \
                       do not resend it. Check get_message_status for delivery."
                );
            }
            bail!("subagent command channel closed: message {message_id} remains queued");
        }
    }
}

/// Apply a child event to its snapshot and return the task name the child is
/// running under now, which a reuse assignment may have changed since spawn.
async fn update_from_session_event(
    table: &Arc<Mutex<SubagentTable>>,
    session_id: Uuid,
    event: &SessionEvent,
) -> Option<String> {
    let mut table = table.lock().await;
    let entry = table.entries.get_mut(&session_id)?;
    if event.sequence > 0
        && entry
            .snapshot
            .source
            .is_some_and(|source| event.sequence <= source.child_sequence)
    {
        return None;
    }
    crate::PromptCacheObservation::apply(&mut entry.snapshot.usage.prompt_cache, event);
    match &event.kind {
        SessionEventKind::SessionConfigured {
            provider,
            model,
            effort,
            ..
        }
        | SessionEventKind::TurnStarted {
            provider,
            model,
            effort,
            ..
        } => {
            entry.snapshot.provider = *provider;
            entry.snapshot.model = model.clone();
            entry.snapshot.effort = effort.clone();
            if let SessionEventKind::SessionConfigured {
                fast, ultrafast, ..
            } = &event.kind
            {
                entry.snapshot.fast = *fast;
                entry.snapshot.ultrafast = *ultrafast;
            }
            if matches!(event.kind, SessionEventKind::TurnStarted { .. }) {
                // A new turn by any route ends that interrupt. Not a Running
                // status: the interrupt itself records Running ("cancelling").
                entry.snapshot.interrupted_by = None;
            }
        }
        SessionEventKind::StatusChanged {
            status,
            detail,
            lifecycle,
        } => {
            let lifecycle = lifecycle.unwrap_or_else(|| {
                legacy_lifecycle(SubagentLifecycle::from(*status).into(), detail.as_deref())
            });
            if entry.snapshot.status.is_terminal()
                && !matches!(
                    lifecycle,
                    SubagentLifecycle::Stopped | SubagentLifecycle::Failed
                )
            {
                // Only an authorized wake may leave a terminal worker state.
                // Consume stale actor output without undoing that overlay.
                entry.snapshot.advance(Some(event.sequence));
            } else {
                entry.snapshot.set_lifecycle(lifecycle, detail.clone());
                entry.snapshot.advance(Some(event.sequence));
            }
            // An idle child stays reusable for the life of the parent, so its
            // actor would otherwise retain the whole conversation between
            // turns. Release that in-memory context: the actor stays live and
            // addressable, and the durable journal is untouched.
            if entry.snapshot.status == SubagentStatus::Ready
                && let Some(commands) = &entry.commands
            {
                let _ = commands.try_send(HostCommand::ReleaseRetainedContext { session_id });
            }
        }
        SessionEventKind::Message {
            actor: EventActor::Assistant,
            text,
            status: MessageStatus::Complete,
            ..
        } => entry.snapshot.final_text = Some(text.clone()),
        SessionEventKind::UsageUpdated {
            input_tokens,
            output_tokens,
            total_tokens,
            cached_input_tokens,
            cache_creation_input_tokens,
            context_tokens,
            cost_microusd,
            cost_basis,
            ..
        } => {
            let had_usage = entry.snapshot.usage.cost_complete.is_some()
                || entry.snapshot.usage.total_tokens > 0
                || entry.snapshot.usage.input_tokens > 0
                || entry.snapshot.usage.output_tokens > 0
                || entry.snapshot.usage.cost_microusd.is_some();
            let usage_bearing = *total_tokens > 0
                || *input_tokens > 0
                || *output_tokens > 0
                || *cached_input_tokens > 0
                || *cache_creation_input_tokens > 0
                || cost_microusd.is_some();
            if usage_bearing {
                entry.snapshot.usage.cost_complete = if cost_microusd.is_none() {
                    Some(false)
                } else if !had_usage {
                    Some(true)
                } else {
                    entry.snapshot.usage.cost_complete
                };
            }
            entry.snapshot.usage.input_tokens = entry
                .snapshot
                .usage
                .input_tokens
                .saturating_add(*input_tokens);
            entry.snapshot.usage.cached_input_tokens = entry
                .snapshot
                .usage
                .cached_input_tokens
                .saturating_add(*cached_input_tokens);
            entry.snapshot.usage.cache_creation_input_tokens = entry
                .snapshot
                .usage
                .cache_creation_input_tokens
                .saturating_add(*cache_creation_input_tokens);
            entry.snapshot.usage.output_tokens = entry
                .snapshot
                .usage
                .output_tokens
                .saturating_add(*output_tokens);
            entry.snapshot.usage.total_tokens = entry
                .snapshot
                .usage
                .total_tokens
                .saturating_add(*total_tokens);
            if context_tokens.is_some() {
                entry.snapshot.usage.context_tokens = *context_tokens;
            }
            entry.snapshot.usage.cost_basis = crate::session_store::cumulative_cost_basis(
                entry.snapshot.usage.cost_microusd,
                &entry.snapshot.usage.cost_basis,
                *cost_microusd,
                cost_basis,
            );
            entry.snapshot.usage.cost_microusd =
                match (entry.snapshot.usage.cost_microusd, cost_microusd) {
                    (Some(current), Some(additional)) => Some(current.saturating_add(*additional)),
                    (None, Some(value)) => Some(*value),
                    (current, None) => current,
                };
        }
        SessionEventKind::ContextWindowUpdated { context_tokens, .. } => {
            entry.snapshot.usage.context_tokens = Some(*context_tokens);
        }
        _ => {}
    }
    // A status change is the child starting or finishing a turn; usage,
    // title and capability refreshes are bookkeeping, not activity.
    if event.kind.advances_activity_clock()
        || matches!(event.kind, SessionEventKind::StatusChanged { .. })
    {
        entry.snapshot.updated_at = entry.snapshot.updated_at.max(event.created_at);
    }
    if event.sequence > 0 && !matches!(event.kind, SessionEventKind::StatusChanged { .. }) {
        entry.snapshot.advance(Some(event.sequence));
    }
    Some(entry.snapshot.task_name.clone())
}

fn project_child_state(snapshot: &mut SubagentSnapshot, state: &crate::SessionState) {
    if let Some(status) = state.status {
        let lifecycle = state.status_lifecycle.unwrap_or_else(|| {
            legacy_lifecycle(
                SubagentLifecycle::from(status).into(),
                state.status_detail.as_deref(),
            )
        });
        snapshot.set_lifecycle(lifecycle, state.status_detail.clone());
    }
    let mut previous = snapshot.source.unwrap_or(SubagentSourceCursor {
        child_sequence: 0,
        revision: 0,
    });
    if let Some(registered) = state
        .subagent_registration
        .as_ref()
        .and_then(|agent| agent.source)
        && registered.revision > previous.revision
        && registered.child_sequence >= previous.child_sequence
    {
        previous = registered;
    }
    snapshot.source = Some(SubagentSourceCursor {
        child_sequence: previous.child_sequence.max(state.latest_sequence),
        revision: previous
            .revision
            .checked_add(
                state
                    .latest_sequence
                    .saturating_sub(previous.child_sequence),
            )
            .expect("subagent revision exhausted"),
    });
    if let Some(updated_at) = state.activity_at {
        snapshot.updated_at = snapshot.updated_at.max(updated_at);
    }
    if let Some(config) = &state.configuration {
        snapshot.provider = config.provider;
        snapshot.model = config.model.clone();
        snapshot.effort = config.effort.clone();
        snapshot.fast = config.fast;
        snapshot.ultrafast = config.ultrafast;
    }
    snapshot.final_text = state.latest_response.clone();
    snapshot.usage = SubagentUsage {
        prompt_cache: state.prompt_cache.clone(),
        input_tokens: state.usage.input_tokens,
        cached_input_tokens: state.usage.cached_input_tokens,
        cache_creation_input_tokens: state.usage.cache_creation_input_tokens,
        output_tokens: state.usage.output_tokens,
        total_tokens: state.usage.total_tokens,
        context_tokens: state.usage.context_tokens,
        cost_microusd: state.usage.cost_microusd,
        cost_basis: state.usage.cost_basis.clone(),
        cost_complete: state.usage.cost_complete,
    };
}

/// Resume a child parked by a lost store connection once the store has had
/// time to come back. Its journal still ends mid-turn, so the work is intact.
///
/// The explicit boxed type matters: waking starts the child's actor again,
/// whose start path awaits this, so an inferred future type would contain
/// itself.
fn resume_after_store_loss(
    coordinator: SubagentCoordinator,
    session_id: Uuid,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async move {
        tokio::time::sleep(STORE_LOSS_RESUME_DELAY).await;
        let parked = coordinator
            .get(session_id)
            .await
            .is_some_and(|agent| agent.lifecycle() == SubagentLifecycle::DormantInterrupted);
        if parked
            && let Err(error) = coordinator
                .followup_task(&session_id.to_string(), RESUME_AFTER_STORE_LOSS)
                .await
        {
            tracing::warn!(%session_id, %error, "could not resume a child parked by a lost store connection");
        }
    })
}

/// The actor stopped because the journal connection was lost or saturated,
/// not because its work is wrong.
fn is_store_connection_loss(error: &anyhow::Error) -> bool {
    // Matched by text too: the error can cross a task boundary as a message.
    crate::session_store::postgres::transient_connection_error(error)
        || error.chain().any(|cause| {
            let text = cause.to_string();
            text.starts_with("pool timed out while waiting for an open connection")
                || text.starts_with("error communicating with database")
        })
}

async fn finish_agent(
    table: &Arc<Mutex<SubagentTable>>,
    session_id: Uuid,
    error: Option<anyhow::Error>,
) -> Option<SubagentActivity> {
    let mut table = table.lock().await;
    let parked_mid_task = table
        .parking
        .as_ref()
        .map(|busy| busy.contains(&session_id));
    let entry = table.entries.get_mut(&session_id)?;
    // A lost or saturated journal connection says nothing about this child's
    // work. Park it wakeable instead of failing it for good; its journal still
    // ends in flight, so a restore resumes it too.
    let store_busy = error.as_ref().is_some_and(is_store_connection_loss);
    let lifecycle = match (&error, parked_mid_task) {
        (Some(_), _) if !store_busy => SubagentLifecycle::Failed,
        (Some(_), _) | (None, Some(true)) => SubagentLifecycle::DormantInterrupted,
        (None, Some(false)) => SubagentLifecycle::Dormant,
        (None, None) => SubagentLifecycle::Stopped,
    };
    let detail = match (error, parked_mid_task) {
        (Some(error), _) if !store_busy => Some(format!("{error:#}")),
        (Some(_), _) => Some(PARKED_STORE_LOST.to_string()),
        (None, Some(true)) => Some(PARKED_MID_TASK.to_string()),
        (None, Some(false)) => Some(PARKED_WITH_PARENT.to_string()),
        (None, None) => None,
    };
    entry.snapshot.transition(lifecycle, detail, None);
    entry.commands = None;
    entry.control = None;
    if entry.snapshot.status == SubagentStatus::Ready {
        entry.dormant = true;
        return Some(SubagentActivity::Completed {
            agent: entry.snapshot.clone(),
        });
    }
    Some(if entry.snapshot.status == SubagentStatus::Failed {
        SubagentActivity::Failed {
            agent: entry.snapshot.clone(),
        }
    } else {
        SubagentActivity::Stopped {
            agent: entry.snapshot.clone(),
        }
    })
}

/// A runtime script emits images by returning `{ borg_attachments: [...] }`
/// as its value; the key is lifted beside `value` so the native harness
/// attaches the images to the tool result instead of leaving base64 text.
fn lift_runtime_value_attachments(mut result: Value) -> Value {
    let key = crate::native_harness::TOOL_RESULT_ATTACHMENTS_KEY;
    let lifted = result
        .get_mut("value")
        .and_then(Value::as_object_mut)
        .and_then(|value| value.remove(key));
    if let Some(Value::Array(lifted)) = lifted
        && let Some(object) = result.as_object_mut()
    {
        match object.get_mut(key).and_then(Value::as_array_mut) {
            Some(existing) => existing.extend(lifted),
            None => {
                object.insert(key.to_string(), Value::Array(lifted));
            }
        }
    }
    result
}

/// Build a compact single-hunk unified diff for file overwrites by trimming
/// matching leading and trailing lines while preserving up to 3 context lines.
fn build_compact_unified_diff(
    path: &str,
    previous: &str,
    updated: &str,
    max_bytes: usize,
) -> Option<String> {
    let old_lines: Vec<&str> = previous.lines().collect();
    let new_lines: Vec<&str> = updated.lines().collect();
    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old_lines.len() - prefix
        && suffix < new_lines.len() - prefix
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let old_mid_end = old_lines.len() - suffix;
    let new_mid_end = new_lines.len() - suffix;
    if prefix == old_mid_end && prefix == new_mid_end {
        return None;
    }
    let ctx_before = prefix.saturating_sub(3);
    let old_end = (old_mid_end + 3).min(old_lines.len());
    let new_end = (new_mid_end + 3).min(new_lines.len());
    let old_start_line = if old_end > ctx_before {
        ctx_before + 1
    } else {
        ctx_before
    };
    let new_start_line = if new_end > ctx_before {
        ctx_before + 1
    } else {
        ctx_before
    };
    let mut out = format!(
        "--- {path}\n+++ {path}\n@@ -{},{} +{},{} @@",
        old_start_line,
        old_end - ctx_before,
        new_start_line,
        new_end - ctx_before,
    );
    let mut push_line = |prefix_char: char, line: &str| -> bool {
        if out.len() + line.len() + 3 > max_bytes {
            return false;
        }
        out.push('\n');
        out.push(prefix_char);
        out.push_str(line);
        true
    };
    let mut truncated = false;
    for line in &old_lines[ctx_before..prefix] {
        if !push_line(' ', line) {
            truncated = true;
            break;
        }
    }
    if !truncated {
        for line in &old_lines[prefix..old_mid_end] {
            if !push_line('-', line) {
                truncated = true;
                break;
            }
        }
    }
    if !truncated {
        for line in &new_lines[prefix..new_mid_end] {
            if !push_line('+', line) {
                truncated = true;
                break;
            }
        }
    }
    if !truncated {
        for line in &old_lines[old_mid_end..old_end] {
            if !push_line(' ', line) {
                truncated = true;
                break;
            }
        }
    }
    if truncated {
        out.push_str("\n… (diff truncated)");
    }
    Some(out)
}

#[cfg(test)]
mod tests;
mod wait;
use wait::WaitSignals;

/// Unix domain sockets have a hard limit on their path: `sun_path` is 104 bytes
/// on macOS and the BSDs, 108 on Linux. The session runtime directory can
/// easily exceed that on macOS, where the per-user temporary directory alone is
/// ~48 bytes before any session identifier is appended — so binding inside it
/// fails with `path must be shorter than SUN_LEN` and takes the whole session
/// down with it.
///
/// Prefer the runtime directory, because keeping the socket beside the rest of
/// the session state is what makes cleanup and inspection obvious. Fall back to
/// a short private directory only when the preferred path will not fit.
#[cfg(unix)]
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;

#[cfg(unix)]
fn unix_socket_path_fits(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().len() < MAX_UNIX_SOCKET_PATH_BYTES
}

#[cfg(unix)]
fn agent_tool_socket_path(runtime_dir: &Path, session_id: Uuid) -> Result<PathBuf> {
    // `simple` drops the hyphens, buying four bytes for free.
    let name = format!("{}.sock", session_id.simple());
    let preferred = runtime_dir.join(&name);
    if unix_socket_path_fits(&preferred) {
        return Ok(preferred);
    }
    let short = short_socket_dir()?;
    let fallback = short.join(&name);
    anyhow::ensure!(
        unix_socket_path_fits(&fallback),
        "agent tool socket path is too long even under {}",
        short.display()
    );
    Ok(fallback)
}

/// Create a fresh, private directory with a short path.
///
/// `create_dir` fails if anything already exists at the name — including a
/// symlink — so a successful call proves we created it and therefore own it.
/// That is what makes this safe to place under a world-writable `/tmp`.
#[cfg(unix)]
fn short_socket_dir() -> Result<PathBuf> {
    let base = Path::new("/tmp");
    for _ in 0..8 {
        let candidate = base.join(format!(
            ".borg-{}",
            &Uuid::new_v4().simple().to_string()[..12]
        ));
        match std::fs::create_dir(&candidate) {
            Ok(()) => {
                std::fs::set_permissions(&candidate, Permissions::from_mode(0o700))
                    .with_context(|| format!("failed to secure {}", candidate.display()))?;
                return Ok(candidate);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to create {}", candidate.display()));
            }
        }
    }
    anyhow::bail!("could not create a short directory for the agent tool socket")
}

#[cfg(all(test, unix))]
mod socket_path_tests {
    use super::*;

    #[test]
    fn a_short_runtime_directory_is_used_directly() {
        let session = Uuid::new_v4();
        let path = agent_tool_socket_path(Path::new("/tmp/borg-test"), session).expect("path");
        assert!(path.starts_with("/tmp/borg-test"));
        assert!(unix_socket_path_fits(&path));
    }

    #[test]
    fn an_overlong_runtime_directory_falls_back_to_a_short_path() {
        let deep = PathBuf::from(format!("/tmp/{}", "d".repeat(120)));
        let session = Uuid::new_v4();
        let path = agent_tool_socket_path(&deep, session).expect("path");
        assert!(
            !path.starts_with(&deep),
            "should not use the overlong directory"
        );
        assert!(
            unix_socket_path_fits(&path),
            "fallback must fit in sun_path: {}",
            path.display()
        );
        // The fallback directory is created privately; clean it up.
        if let Some(parent) = path.parent() {
            let mode = std::fs::metadata(parent).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "fallback directory must be private");
            std::fs::remove_dir_all(parent).ok();
        }
    }

    #[test]
    fn the_macos_socket_limit_is_respected() {
        // The exact case that failed: macOS per-user temp + session subdirectory.
        let runtime = PathBuf::from(
            "/var/folders/h0/twccxwr971j2bs699hk_k9w00000gn/T/.tmp9Neylt/agent-tools",
        );
        let path = agent_tool_socket_path(&runtime, Uuid::new_v4()).expect("path");
        assert!(
            unix_socket_path_fits(&path),
            "{} is too long",
            path.display()
        );
        if let Some(parent) = path.parent()
            && parent.starts_with("/tmp/.borg-")
        {
            std::fs::remove_dir_all(parent).ok();
        }
    }
}

#[cfg(unix)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaneWorkspaceArgs {
    op: String,
    project: PathBuf,
    root: Option<PathBuf>,
    task: Option<String>,
    #[serde(default)]
    shared_cargo: bool,
    #[serde(default)]
    force: bool,
    globs: Option<Vec<String>>,
    work_id: Option<Uuid>,
    freeze_id: Option<Uuid>,
    reason: Option<String>,
    note: Option<String>,
    deadline_secs: Option<u64>,
    cap_gib: Option<u64>,
}

#[cfg(unix)]
impl AgentToolDispatcher {
    async fn call_lane_workspace(&self, args: LaneWorkspaceArgs) -> Result<Value> {
        use borg_lanes::workspace::hygiene;
        ensure!(
            self.shared_work.is_some(),
            "workspace coordination requires shared_work capability"
        );
        let project = args.project.canonicalize().context("project must exist")?;
        let team = self
            .subagents
            .as_ref()
            .context("workspace coordination requires multiplayer session directory")?;
        let journal = self
            .journal
            .as_ref()
            .context("session journal unavailable")?;
        // Only act on the caller's repository; another project's local paths
        // must not be addressable through this session-scoped MCP tool.
        let same_repo = |path: &Path| -> Result<PathBuf> {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(path)
                .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
                .output()?;
            ensure!(output.status.success(), "project is not a Git repository");
            Ok(PathBuf::from(String::from_utf8(output.stdout)?.trim()).canonicalize()?)
        };
        ensure!(
            same_repo(&project)? == same_repo(&self.runtime_root)?,
            "project must be in the caller's Git repository"
        );
        let binding = journal
            .workspace_binding(self.actor_session_id)
            .await?
            .context("workspace binding required")?;
        let store = team.workspace_store().await?;
        let mut active = Vec::new();
        let mut exited = Vec::new();
        for instance in store.list_instances(true).await? {
            let id = instance.participant.id;
            if journal.workspace_binding(id).await?.is_none() {
                continue;
            }
            let owner_running =
                crate::local_session_owner_is_active(&team.journal_root, id).unwrap_or(false);
            let socket = crate::session_control_socket_path(&team.journal_root, id);
            let live = owner_running || crate::session_control_socket_is_reachable(&socket).await;
            if live {
                if let Some(cwd) = instance.cwd {
                    active.push((id, PathBuf::from(cwd)));
                }
            } else if instance.exited_at.is_some() {
                exited.push(id)
            }
        }
        let budget = hygiene::WorkspaceBudgets::from_env()?;
        let value = match args.op.as_str() {
            "create" => {
                let task = args.task.context("task required")?;
                let root = args
                    .root
                    .unwrap_or_else(|| project.parent().unwrap_or(&project).join("borg-wt"));
                json!(hygiene::create_worktree(
                    &project,
                    &root,
                    &task,
                    self.actor_session_id,
                    args.shared_cargo,
                    &budget
                )?)
            }
            "list" => json!(hygiene::inventory(&project, &active)?),
            "gc" => {
                let mut candidates = Vec::new();
                for mut tree in hygiene::inventory(&project, &active)? {
                    let exit_confirmed = tree.owner.is_some_and(|id| exited.contains(&id));
                    tree.owner_gone = exit_confirmed;
                    let eligible = (tree.gc_reason.is_some()
                        || (args.force
                            && (tree.merged || tree.abandoned)
                            && !tree.owner_live
                            && tree.owner.is_some()))
                        && exit_confirmed;
                    let protection = if tree.owner.is_none() {
                        "unmanaged or unknown owner"
                    } else if tree.owner_live {
                        "live owner"
                    } else if !tree.merged && !tree.abandoned {
                        "unmerged branch"
                    } else if tree.dirty && !args.force {
                        "dirty; explicit force required"
                    } else if !exit_confirmed {
                        "owner exit unconfirmed"
                    } else {
                        "none"
                    };
                    candidates.push(json!({"tree":tree,"owner_exit_confirmed":exit_confirmed,
                        "eligible":eligible,"protection":protection,"removed":false}));
                }
                json!({"dry_run": true, "candidates":candidates})
            }
            "budget" => {
                let disk = hygiene::disk_available(&project)?;
                let ram = hygiene::ram_available()?;
                let admission = hygiene::assess_admission(&budget, disk, ram, 0, 0, 0, 0);
                if let Some(reason) = &admission.reason {
                    team.broadcast_message_as(self.actor_session_id,
                        &format!("Workspace pressure: {reason}; pause new builds and inspect `borg worktree gc`. Do not delete an active or dirty worktree.")).await?;
                }
                json!(admission)
            }
            "target_status" => {
                let cap = args
                    .cap_gib
                    .unwrap_or(24)
                    .checked_mul(1024 * 1024 * 1024)
                    .context("target cap overflows u64")?;
                json!(hygiene::target_usage(
                    &hygiene::inventory(&project, &active)?,
                    cap
                )?)
            }
            "freeze_preview" => json!(hygiene::freeze_preview(
                &project,
                &args.globs.context("globs required")?,
                &active
            )?),
            "freeze_status" => json!(hygiene::freeze_status(&project)?),
            "freeze" => {
                let work_id = args
                    .work_id
                    .context("claimed shared_work work_id required")?;
                // Shared work remains the durable authority. A local freeze
                // cannot be started with an unrelated or unclaimed work ID.
                let mut cursor = 0;
                let mut created = false;
                let mut claimant = None;
                let mut exhausted = false;
                for _ in 0..100 {
                    let events = store
                        .replay(binding.workspace_id, binding.participant_id, cursor, 1000)
                        .await?;
                    let len = events.len();
                    for event in events {
                        cursor = event.sequence;
                        match event.kind {
                            WorkspaceEventKind::WorkCreated { work, .. } if work.id == work_id => {
                                created = true
                            }
                            WorkspaceEventKind::WorkClaimed { claim, .. }
                                if claim.work_id == work_id =>
                            {
                                claimant = Some(claim.claimant_id)
                            }
                            _ => {}
                        }
                    }
                    if len < 1000 {
                        exhausted = true;
                        break;
                    }
                }
                ensure!(
                    exhausted && created && claimant == Some(binding.participant_id),
                    "shared_work must exist here and be claimed by the requesting participant"
                );
                let freeze = hygiene::request_freeze(
                    &project,
                    args.work_id
                        .context("claimed shared_work work_id required")?,
                    self.actor_session_id,
                    args.globs.context("globs required")?,
                    args.reason.context("reason required")?,
                    args.deadline_secs.unwrap_or(1800),
                    &active,
                )?;
                team.broadcast_message_as(self.actor_session_id, &format!(
                    "Freeze requested for {:?} (shared work {}). Ack freeze {} before deadline {}; preserve dirty edits and coordinate with owner {}.",
                    freeze.globs, freeze.work_id, freeze.id, freeze.deadline_unix, binding.participant_id)).await?;
                json!(freeze)
            }
            "ack" => json!(hygiene::acknowledge_freeze(
                &project,
                args.freeze_id.context("freeze_id required")?,
                self.actor_session_id
            )?),
            "land" => json!(hygiene::land_freeze(
                &project,
                args.freeze_id.context("freeze_id required")?,
                self.actor_session_id,
                args.note.context("where did X move note required")?,
                &active
            )?),
            "unfreeze" | "abort" => {
                let freeze = hygiene::finish_freeze(
                    &project,
                    args.freeze_id.context("freeze_id required")?,
                    self.actor_session_id,
                    args.op == "abort",
                )?;
                team.broadcast_message_as(
                    self.actor_session_id,
                    &format!(
                        "Freeze {} {:?} for {:?}. {}",
                        freeze.id,
                        freeze.status,
                        freeze.globs,
                        freeze
                            .moved_note
                            .as_deref()
                            .unwrap_or("Aborted; no changes landed.")
                    ),
                )
                .await?;
                json!(freeze)
            }
            _ => bail!("unknown lane_workspace operation"),
        };
        Ok(value)
    }
}
