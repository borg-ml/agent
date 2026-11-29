//! Shared stream contracts, subscription account metadata, and compatibility adapters.

#![cfg_attr(not(any(feature = "codex", feature = "claude")), allow(dead_code))]

use crate::mcp::ExternalMcpServer;
use crate::runtime::ProviderCallUsage;
use crate::{ProviderAuthBundle, ProviderAuthProvider, ProviderChannel};
#[cfg(not(feature = "claude"))]
use anyhow::bail;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

#[path = "opencode_stream.rs"]
mod opencode_stream;

pub use opencode_stream::{
    resolve_model as resolve_opencode_model, run_opencode_local_chat_stream,
};

#[path = "grok_stream.rs"]
mod grok_stream;

pub use grok_stream::run_grok_local_chat_stream;

#[path = "muse_stream.rs"]
mod muse_stream;

pub use muse_stream::run_muse_local_chat_stream;

fn complete_tool_action(input: &Value) -> Option<String> {
    let action = input.get("action")?.as_str()?.trim();
    (!action.is_empty() && action.chars().count() <= 64).then(|| action.to_string())
}

/// Why a provider turn failed, decided where the cause is still known.
///
/// Downstream retry policy used to be recovered by matching substrings against
/// whatever prose the failure happened to carry. That is guesswork: a genuine
/// disconnect worded as "unexpected EOF during chunk size line" matched nothing
/// and was billed as a goal failure. The transport layer holds a typed
/// `reqwest::Error`/`io::Error` and knows the answer exactly, so it decides
/// once, here, and the decision travels with the error.
///
/// `Unknown` is not a failure of this scheme: it marks errors reported *by* a
/// provider as text (a model API's own message), where prose matching remains
/// the only signal available and stays the fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderErrorKind {
    /// The transport died mid-flight: reset, refused, timed out, DNS failure,
    /// or a body that stopped before it was complete. Always worth retrying,
    /// and never evidence that the work itself is failing.
    ConnectionLost,
    /// The provider is alive and refusing for a reason retrying cannot fix
    /// (auth, billing, quota). Retrying burns budget and hides the cause.
    Fatal,
    /// The request was refused because the conversation, plus the output still
    /// to be generated, does not fit the model's context window. Distinct from
    /// `Fatal` because the harness can recover it by dropping the oldest
    /// context and retrying, and distinct from `ConnectionLost` because
    /// retrying the identical request cannot succeed.
    ContextLength,
    /// No typed signal available; fall back to inspecting the message text.
    Unknown,
}

/// A provider failure that still knows why it happened.
///
/// Carried through the existing `anyhow` plumbing so the session layer can
/// downcast for the typed kind instead of re-reading the formatted string.
#[derive(Debug, Clone)]
pub struct ProviderStreamError {
    pub kind: ProviderErrorKind,
    pub message: String,
}

impl std::fmt::Display for ProviderStreamError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ProviderStreamError {}

impl ProviderErrorKind {
    /// Classify a transport error while the typed cause is still in hand.
    ///
    /// A truncated body is the case that motivated all of this: hyper reports
    /// it as a decode error, but the turn died because the connection did.
    pub fn from_transport(error: &reqwest::Error) -> Self {
        if error.is_connect() || error.is_timeout() || error.is_request() {
            return Self::ConnectionLost;
        }
        if error.is_body() || error.is_decode() {
            // Distinguish a body that stopped early from a body that arrived
            // intact but was unparseable: only the former is a lost connection.
            let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
            while let Some(error) = source {
                let text = error.to_string().to_ascii_lowercase();
                if text.contains("unexpected eof")
                    || text.contains("incomplete")
                    || text.contains("connection")
                    || text.contains("end of file")
                {
                    return Self::ConnectionLost;
                }
                source = error.source();
            }
        }
        Self::Unknown
    }
}

/// Recover the typed kind from an error that has already been wrapped in
/// context on its way up.
///
/// `anyhow` keeps the whole cause chain, so the original `reqwest::Error` is
/// still reachable behind however many `.context(...)` layers were added. That
/// is the difference between reading the cause and guessing from the rendered
/// message: the classification here is the same one the transport would have
/// made at the moment it failed.
pub fn classify_provider_error(error: &anyhow::Error) -> ProviderErrorKind {
    for cause in error.chain() {
        if let Some(typed) = cause.downcast_ref::<ProviderStreamError>() {
            return typed.kind;
        }
        // The native path fails with this instead, and it flattens its cause
        // into a string, so its recorded kind is the only signal left.
        if let Some(typed) = cause.downcast_ref::<super::ProviderCallError>()
            && typed.kind != ProviderErrorKind::Unknown
        {
            return typed.kind;
        }
        if let Some(transport) = cause.downcast_ref::<reqwest::Error>() {
            let kind = ProviderErrorKind::from_transport(transport);
            if kind != ProviderErrorKind::Unknown {
                return kind;
            }
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind;
            if matches!(
                io.kind(),
                ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::ConnectionRefused
                    | ErrorKind::BrokenPipe
                    | ErrorKind::UnexpectedEof
                    | ErrorKind::TimedOut
                    | ErrorKind::NotConnected
            ) {
                return ProviderErrorKind::ConnectionLost;
            }
        }
    }
    // Many provider APIs report a context-length refusal only as prose in an
    // error body, and the native path flattens its typed cause into that
    // message. It is not a transport failure and cannot be fixed by retrying
    // the identical request, so it must not fall through to `Unknown`, where
    // the caller would treat it as an ordinary transient failure.
    if provider_error_is_context_length(&format!("{error:#}")) {
        return ProviderErrorKind::ContextLength;
    }
    ProviderErrorKind::Unknown
}

/// Whether a rendered provider error reports that the request exceeded the
/// model's context window. Phrasing varies across vendors, so match the
/// established spellings rather than one vendor's wording.
pub(super) fn provider_error_is_context_length(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "context length",
        "context_length",
        "context limit",
        "maximum context",
        "max context",
        "context window",
        "too many tokens",
        "input is too long",
        "prompt is too long",
        "reduce the length",
        "exceeds the maximum",
    ]
    .iter()
    .any(|pattern| text.contains(pattern))
}

#[derive(Debug, Clone)]
pub enum ChatStreamEvent {
    ProviderEvent {
        kind: String,
        payload: Value,
        raw_payload: Option<Value>,
        stream_channel: Option<String>,
        content_text: Option<String>,
        provider_item_id: Option<String>,
        tool_use_id: Option<String>,
        tool_name: Option<String>,
    },
    Delta(String),
    ReasoningDelta(String),
    Narration {
        text: String,
    },
    Phase {
        name: String,
        input: Value,
    },
    ToolCallGenerating {
        id: Option<String>,
    },
    ToolCallInputDelta {
        id: Option<String>,
    },
    ToolCallAction {
        id: Option<String>,
        action: String,
    },
    ToolCall {
        id: String,
        name: String,
        input: Value,
    },
    ToolCallUpdate {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        output: String,
        is_error: bool,
        input: Option<Value>,
    },
    ApprovalRequested {
        approval_id: String,
        title: String,
        detail: String,
        command: Option<String>,
    },
    ProviderInteractionRequested {
        interaction_id: String,
        kind: String,
        title: String,
        detail: String,
        payload: Value,
    },
    Done {
        final_text: String,
        usage: Option<ProviderCallUsage>,
        session_id: Option<String>,
        provider_turn_id: Option<String>,
    },
    Failed {
        error: String,
        /// Decided at the point of failure; `Unknown` means the message text is
        /// the only signal and prose matching remains the fallback.
        kind: ProviderErrorKind,
    },
}

const STEER_PENDING: u8 = 0;
const STEER_ACCEPTED: u8 = 1;
const STEER_RECALLED: u8 = 2;

/// Atomic ownership handoff for an active-turn steer. The session may recall
/// the prompt while it is pending; a provider claims it immediately before
/// the first irreversible delivery action. Exactly one side can win.
#[derive(Clone, Debug)]
pub struct SteerAdmission(Arc<AtomicU8>);

impl SteerAdmission {
    pub fn pending() -> Self {
        Self(Arc::new(AtomicU8::new(STEER_PENDING)))
    }

    pub fn accept(&self) -> bool {
        self.0
            .compare_exchange(
                STEER_PENDING,
                STEER_ACCEPTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub fn recall(&self) -> bool {
        self.0
            .compare_exchange(
                STEER_PENDING,
                STEER_RECALLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub fn is_accepted(&self) -> bool {
        self.0.load(Ordering::Acquire) == STEER_ACCEPTED
    }

    pub fn is_recalled(&self) -> bool {
        self.0.load(Ordering::Acquire) == STEER_RECALLED
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalAgentPermission {
    FullAccess,
    Auto,
    Manual,
}

#[derive(Clone)]
pub struct ChatProviderAuth {
    pub provider: ProviderAuthProvider,
    pub bundle: ProviderAuthBundle,
    /// Persistent login authority. Native turns never copy rotating tokens.
    pub codex_home: Option<PathBuf>,
    pub claude_config_dir: Option<PathBuf>,
}

impl fmt::Debug for ChatProviderAuth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChatProviderAuth")
            .field("provider", &self.provider)
            .field("bundle", &"<redacted>")
            .field("codex_home", &self.codex_home)
            .field("claude_config_dir", &self.claude_config_dir)
            .finish()
    }
}

#[derive(Clone)]
pub struct ChatGitCredential {
    pub host: String,
    pub username: String,
    pub token: String,
}

impl fmt::Debug for ChatGitCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChatGitCredential")
            .field("host", &self.host)
            .field("username", &self.username)
            .field("token", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct ChatStreamRequest {
    pub prompt: String,
    pub owner_session_id: Option<String>,
    pub client_user_message_id: Option<String>,
    pub attachments: Vec<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: bool,
    pub system_prompt: String,
    pub output_schema: Option<Value>,
    pub mcp_owner_id: Option<String>,
    pub mcp_allowed_scopes: Vec<String>,
    pub mcp_user_id: Option<String>,
    pub mcp_external_servers: Vec<ExternalMcpServer>,
    pub mcp_api_token: Option<String>,
    pub provider_auth: Option<ChatProviderAuth>,
    pub git_credentials: Vec<ChatGitCredential>,
    pub working_directory: Option<PathBuf>,
    pub session_id: Option<String>,
    pub provider_channel: ProviderChannel,
    pub persist_session: Option<bool>,
    pub web_search_allowed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexRateLimitWindow {
    pub used_percent: u8,
    pub window_duration_mins: u64,
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexAccountRateLimits {
    pub plan_type: Option<String>,
    pub primary: Option<CodexRateLimitWindow>,
    pub secondary: Option<CodexRateLimitWindow>,
    pub banked_resets: Option<crate::banked_resets::BankedResetSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeRateLimitWindow {
    pub label: String,
    pub used_percent: u8,
    pub resets_at: Option<DateTime<Utc>>,
    pub global: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeAccountRateLimits {
    pub subscription_type: Option<String>,
    pub rate_limits_available: bool,
    pub windows: Vec<ClaudeRateLimitWindow>,
    pub extra_usage_available: bool,
    /// Set when Claude answered from its persisted usage cache instead of a
    /// fresh fetch; the value is when that cache was last refreshed.
    pub last_known_at: Option<DateTime<Utc>>,
    /// Banked resets (`cedar_ember`) and weekly 5-hour wall reset (`juniper_tide`).
    #[serde(default)]
    pub banked_resets: Option<crate::banked_resets::BankedResetSummary>,
}

/// Read native ChatGPT subscription usage without starting a provider process.
pub async fn read_codex_account_rate_limits(
    auth_file: Option<PathBuf>,
) -> Result<CodexAccountRateLimits> {
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        crate::openai_subscription::usage(auth_file.clone()),
    )
    .await
    .context("timed out reading ChatGPT account limits")??;
    let mut parsed = parse_codex_account_rate_limits(&response)?;
    if parsed
        .banked_resets
        .as_ref()
        .is_some_and(|summary| summary.available_count > 0)
        && let Ok(Ok(details)) = tokio::time::timeout(
            Duration::from_secs(5),
            crate::openai_subscription::list_rate_limit_reset_credits(auth_file),
        )
        .await
    {
        let detailed =
            crate::banked_resets::parse_codex_reset_credits_details(&details, Utc::now());
        if !detailed.is_empty() {
            parsed.banked_resets = Some(detailed);
        }
    }
    Ok(parsed)
}

/// Read subscription usage directly. No provider process or model turn is started.
///
/// Claude throttles its usage endpoint hard, so the newest values per account
/// are kept: a fresh read is reused briefly, and a refused refresh reports the
/// last known values (from the endpoint or Claude's response headers) with
/// their age instead of nothing.
///
/// `fresh` asks the endpoint now, for an explicit user request; otherwise the
/// shared host-wide interval applies.
pub async fn read_claude_account_rate_limits(
    config_dir: Option<&Path>,
    fresh: bool,
) -> Result<ClaudeAccountRateLimits> {
    #[cfg(not(feature = "claude"))]
    {
        let _ = (config_dir, fresh);
        bail!("Claude account limits require the Claude subscription adapter")
    }
    #[cfg(feature = "claude")]
    {
        let access = tokio::time::timeout(Duration::from_secs(10), async {
            let authority = crate::claude_subscription::AuthAuthority::resolve(config_dir)?;
            crate::claude_subscription::discover(authority).await
        })
        .await
        .context("timed out reading Claude account limits")??;
        let account = access.profile.identity.subscription_id();
        let plan = access
            .profile
            .plan_name
            .clone()
            .or_else(|| access.profile.subscription_type.clone());
        let with_plan = |limits: ClaudeAccountRateLimits| ClaudeAccountRateLimits {
            subscription_type: limits.subscription_type.or_else(|| plan.clone()),
            ..limits
        };
        let known = known_claude_usage(&account);
        let last_asked = known
            .as_ref()
            .and_then(|known| known.fetched_at.max(known.attempted_at));
        if !fresh && last_asked.is_some_and(|at| Utc::now() - at < CLAUDE_USAGE_FETCH_INTERVAL) {
            return match known {
                Some(known) if !known.limits.windows.is_empty() => Ok(with_plan(known.limits)),
                _ => anyhow::bail!(
                    "Claude account limits are not known yet; Borg asks again shortly"
                ),
            };
        }
        mark_claude_usage_attempt(&account);
        let fetched = tokio::time::timeout(Duration::from_secs(10), async {
            let usage =
                crate::claude_subscription::usage(&access, &access.profile.identity).await?;
            // The raw endpoint uses percentages. Do not pass the fraction-valued
            // normalized windows into the existing percentage UI parser.
            parse_claude_account_rate_limits(&serde_json::json!({
                "subscription_type":plan,
                "rate_limits_available":true,
                "rate_limits":usage.raw,
            }))
        })
        .await
        .context("timed out reading Claude account limits")
        .and_then(|result| result);
        match (fetched, known) {
            (Ok(limits), _) => {
                remember_claude_usage(&account, limits.clone(), true);
                Ok(limits)
            }
            (Err(_), Some(known)) if !known.limits.windows.is_empty() => {
                Ok(with_plan(ClaudeAccountRateLimits {
                    last_known_at: Some(known.updated_at),
                    ..known.limits
                }))
            }
            (Err(error), _) => Err(error),
        }
    }
}

/// How often any Borg process on this host may ask Claude's usage endpoint.
/// Claude throttles it hard, and every model response already carries the
/// 5-hour and weekly utilization in its headers.
const CLAUDE_USAGE_FETCH_INTERVAL: chrono::TimeDelta = chrono::TimeDelta::minutes(5);

/// Known usage is shared by every Borg process through one small file, so
/// many sessions cost the endpoint one read per interval rather than one
/// each, and usage seen in any session's response headers reaches them all.
#[derive(Clone, Serialize, Deserialize)]
struct KnownClaudeUsage {
    account: String,
    updated_at: DateTime<Utc>,
    /// When the usage endpoint last answered; header updates do not count.
    fetched_at: Option<DateTime<Utc>>,
    /// When any process last asked the endpoint, whether or not it answered.
    #[serde(default)]
    attempted_at: Option<DateTime<Utc>>,
    limits: ClaudeAccountRateLimits,
}

/// Serializes this process's read-modify-write of the shared file; other
/// processes replace it atomically, so a lost update costs one refresh.
static CLAUDE_USAGE_FILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn claude_usage_path() -> Option<PathBuf> {
    if cfg!(test) {
        return Some(
            std::env::temp_dir().join(format!("borg-claude-usage-{}.json", std::process::id())),
        );
    }
    crate::credentials::borg_dir().map(|dir| dir.join("state").join("claude-usage.json"))
}

fn load_claude_usage() -> Vec<KnownClaudeUsage> {
    claude_usage_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn known_claude_usage(account: &str) -> Option<KnownClaudeUsage> {
    load_claude_usage()
        .into_iter()
        .find(|known| known.account == account)
}

fn update_claude_usage(
    account: &str,
    update: impl FnOnce(Option<&KnownClaudeUsage>) -> KnownClaudeUsage,
) {
    let Some(path) = claude_usage_path() else {
        return;
    };
    let _guard = CLAUDE_USAGE_FILE_LOCK.lock();
    let mut entries = load_claude_usage();
    let index = entries.iter().position(|entry| entry.account == account);
    let entry = update(index.map(|index| &entries[index]));
    match index {
        Some(index) => entries[index] = entry,
        None => entries.push(entry),
    }
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let written = path
        .parent()
        .is_some_and(|dir| std::fs::create_dir_all(dir).is_ok())
        && serde_json::to_vec(&entries)
            .is_ok_and(|bytes| std::fs::write(&temporary, bytes).is_ok());
    if written && std::fs::rename(&temporary, &path).is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
}

fn mark_claude_usage_attempt(account: &str) {
    update_claude_usage(account, |previous| {
        let now = Utc::now();
        match previous {
            Some(previous) => KnownClaudeUsage {
                attempted_at: Some(now),
                ..previous.clone()
            },
            None => KnownClaudeUsage {
                account: account.to_owned(),
                updated_at: now,
                fetched_at: None,
                attempted_at: Some(now),
                limits: ClaudeAccountRateLimits {
                    subscription_type: None,
                    rate_limits_available: true,
                    windows: Vec::new(),
                    extra_usage_available: false,
                    last_known_at: None,
                    banked_resets: None,
                },
            },
        }
    });
}

fn remember_claude_usage(account: &str, limits: ClaudeAccountRateLimits, fetched: bool) {
    update_claude_usage(account, |previous| {
        let now = Utc::now();
        KnownClaudeUsage {
            account: account.to_owned(),
            updated_at: now,
            fetched_at: if fetched {
                Some(now)
            } else {
                previous.and_then(|previous| previous.fetched_at)
            },
            attempted_at: previous.and_then(|previous| previous.attempted_at),
            limits: ClaudeAccountRateLimits {
                last_known_at: None,
                ..limits
            },
        }
    });
}

/// Forget the persisted Claude usage cache for `account` (for example right
/// after redeeming a banked reset) so the next read fetches fresh windows.
pub fn clear_claude_usage_cache(account: &str) {
    let Some(path) = claude_usage_path() else {
        return;
    };
    let _guard = CLAUDE_USAGE_FILE_LOCK.lock();
    let mut entries = load_claude_usage();
    let before = entries.len();
    entries.retain(|entry| entry.account != account);
    if entries.len() == before {
        return;
    }
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let written = path
        .parent()
        .is_some_and(|dir| std::fs::create_dir_all(dir).is_ok())
        && serde_json::to_vec(&entries)
            .is_ok_and(|bytes| std::fs::write(&temporary, bytes).is_ok());
    if written && std::fs::rename(&temporary, &path).is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
}

/// Update an account's known usage from the unified rate-limit headers Claude
/// returns on every subscription response, as Claude Code does.
pub(crate) fn record_claude_usage_headers(account: &str, headers: &reqwest::header::HeaderMap) {
    let value = |name: &str| {
        headers
            .get(format!("anthropic-ratelimit-unified-{name}"))
            .and_then(|value| value.to_str().ok())
    };
    let window = |key: &str, label: &str| {
        let used = value(&format!("{key}-utilization"))?
            .parse::<f64>()
            .ok()
            .filter(|used| used.is_finite() && *used >= 0.0)?;
        Some(ClaudeRateLimitWindow {
            label: label.to_owned(),
            used_percent: (used * 100.0).clamp(0.0, 100.0).round() as u8,
            resets_at: value(&format!("{key}-reset"))
                .and_then(|reset| reset.parse::<i64>().ok())
                .and_then(|reset| DateTime::from_timestamp(reset, 0)),
            global: true,
        })
    };
    let observed: Vec<_> = [window("5h", "5-hour"), window("7d", "Weekly")]
        .into_iter()
        .flatten()
        .collect();
    if observed.is_empty() {
        return;
    }
    let mut limits = known_claude_usage(account).map_or(
        ClaudeAccountRateLimits {
            subscription_type: None,
            rate_limits_available: true,
            windows: Vec::new(),
            extra_usage_available: false,
            last_known_at: None,
            banked_resets: None,
        },
        |known| known.limits,
    );
    for window in observed {
        match limits
            .windows
            .iter_mut()
            .find(|known| known.label == window.label)
        {
            Some(known) => *known = window,
            None => limits.windows.push(window),
        }
    }
    remember_claude_usage(account, limits, false);
}

fn parse_claude_account_rate_limits(value: &Value) -> Result<ClaudeAccountRateLimits> {
    let rate_limits_available = value
        .get("rate_limits_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limits = value.get("rate_limits").filter(|value| value.is_object());
    let mut windows = Vec::new();
    for (key, label, global) in [
        ("five_hour", "5-hour", true),
        ("seven_day", "Weekly", true),
        ("seven_day_opus", "Weekly · Opus", false),
        ("seven_day_sonnet", "Weekly · Sonnet", false),
    ] {
        let Some(window) = limits.and_then(|limits| limits.get(key)) else {
            continue;
        };
        let Some(used_percent) = window.get("utilization").and_then(Value::as_f64) else {
            continue;
        };
        let resets_at = window
            .get("resets_at")
            .and_then(Value::as_str)
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            .map(|value| value.with_timezone(&Utc));
        windows.push(ClaudeRateLimitWindow {
            label: label.to_string(),
            used_percent: used_percent.clamp(0.0, 100.0).round() as u8,
            resets_at,
            global,
        });
    }
    // Newer CLIs report per-model weekly windows (for example Fable) as a
    // separate list rather than fixed `seven_day_<model>` keys.
    for scoped in limits
        .and_then(|limits| limits.get("model_scoped"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let (Some(name), Some(used_percent)) = (
            scoped.get("display_name").and_then(Value::as_str),
            scoped.get("utilization").and_then(Value::as_f64),
        ) else {
            continue;
        };
        let label = format!("Weekly · {name}");
        if windows.iter().any(|window| window.label == label) {
            continue;
        }
        windows.push(ClaudeRateLimitWindow {
            label,
            used_percent: used_percent.clamp(0.0, 100.0).round() as u8,
            resets_at: scoped
                .get("resets_at")
                .and_then(Value::as_str)
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
                .map(|value| value.with_timezone(&Utc)),
            global: false,
        });
    }
    let extra_usage = limits.and_then(|limits| limits.get("extra_usage"));
    let extra_usage_available = extra_usage
        .and_then(|usage| usage.get("is_enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && !extra_usage
            .and_then(|usage| usage.get("spend_limit_reached"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let banked_resets = limits
        .and_then(|limits| crate::banked_resets::parse_claude_usage_resets(limits, Utc::now()));
    Ok(ClaudeAccountRateLimits {
        subscription_type: value
            .get("subscription_type")
            .and_then(Value::as_str)
            .map(str::to_string),
        rate_limits_available,
        windows,
        extra_usage_available,
        last_known_at: None,
        banked_resets,
    })
}

/// Check Claude's current local login without starting a model turn or changing credentials.
/// A bounded failure observation from the selected native subscription route;
/// this neither launches software nor reads or rewrites credential contents.
pub fn claude_native_account_verification_failed_recently() -> Result<bool> {
    #[cfg(feature = "claude")]
    {
        super::claude_connector::recent_account_verification_failure(None)
    }
    #[cfg(not(feature = "claude"))]
    {
        Ok(false)
    }
}

pub async fn read_claude_subscription_status() -> Result<bool> {
    #[cfg(feature = "claude")]
    {
        let authority = crate::claude_subscription::AuthAuthority::resolve(None)?;
        crate::claude_subscription::credentials_present(&authority).await
    }
    #[cfg(not(feature = "claude"))]
    {
        Ok(false)
    }
}

/// Read the explicitly selected native subscription authority without refreshing tokens.
pub async fn read_codex_subscription_status() -> Result<bool> {
    Ok(crate::openai_subscription::account()?.is_some())
}

fn parse_codex_account_rate_limits(response: &Value) -> Result<CodexAccountRateLimits> {
    let limits = response
        .get("rate_limit")
        .filter(|limits| limits.is_object())
        .context("ChatGPT usage response omitted rate limits")?;
    Ok(CodexAccountRateLimits {
        plan_type: response
            .get("plan_type")
            .and_then(Value::as_str)
            .map(str::to_owned),
        primary: parse_codex_rate_limit_window(limits.get("primary_window"))?,
        secondary: parse_codex_rate_limit_window(limits.get("secondary_window"))?,
        banked_resets: crate::banked_resets::parse_codex_usage_reset_summary(response),
    })
}

fn parse_codex_rate_limit_window(value: Option<&Value>) -> Result<Option<CodexRateLimitWindow>> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let used_percent = value
        .get("used_percent")
        .and_then(Value::as_u64)
        .context("ChatGPT usage response omitted rate-limit usage")?
        .min(100) as u8;
    let seconds = value
        .get("limit_window_seconds")
        .and_then(Value::as_u64)
        .context("ChatGPT usage response omitted rate-limit window")?;
    Ok(Some(CodexRateLimitWindow {
        used_percent,
        window_duration_mins: seconds.div_ceil(60),
        resets_at: value.get("reset_at").and_then(Value::as_i64),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_context_length_refusal_classifies_as_recoverable_not_unknown() {
        // A prose refusal from an API error body, and the native path flattens
        // typed causes into exactly this kind of message.
        let refused = anyhow::anyhow!(
            "This model's maximum context length is 128000 tokens, however you requested 140000 tokens"
        );
        assert_eq!(
            classify_provider_error(&refused),
            ProviderErrorKind::ContextLength
        );
        // Codex's own wording, which reaches the classifier as prose too.
        let codex = anyhow::anyhow!(
            "Codex context limit reached; compact the conversation before trying again. HTTP 400."
        );
        assert_eq!(
            classify_provider_error(&codex),
            ProviderErrorKind::ContextLength
        );
        // An unrelated provider failure must stay `Unknown`, so it is not
        // mistaken for something compaction can fix.
        let other = anyhow::anyhow!("the model produced malformed tool arguments");
        assert_eq!(classify_provider_error(&other), ProviderErrorKind::Unknown);
    }

    #[test]
    fn codex_account_rate_limits_parse_native_usage_shape() {
        let parsed = parse_codex_account_rate_limits(&serde_json::json!({
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 49,
                    "limit_window_seconds": 604800,
                    "reset_at": 1788137121
                },
                "secondary_window": null
            }
        }))
        .expect("Codex account limits");

        assert_eq!(parsed.plan_type.as_deref(), Some("pro"));
        assert_eq!(
            parsed.primary,
            Some(CodexRateLimitWindow {
                used_percent: 49,
                window_duration_mins: 10080,
                resets_at: Some(1788137121),
            })
        );
        assert_eq!(parsed.secondary, None);
    }

    #[test]
    fn steer_admission_has_exactly_one_winner() {
        let recalled = SteerAdmission::pending();
        assert!(recalled.recall());
        assert!(!recalled.accept());
        assert!(!recalled.is_accepted());

        let accepted = SteerAdmission::pending();
        assert!(accepted.accept());
        assert!(!accepted.recall());
        assert!(accepted.is_accepted());
    }

    #[test]
    fn claude_account_rate_limits_parse_control_response_shape() {
        let parsed = parse_claude_account_rate_limits(&serde_json::json!({
            "subscription_type": "pro",
            "rate_limits_available": true,
            "rate_limits": {
                "five_hour": {
                    "utilization": 100,
                    "resets_at": "2026-08-30T23:40:00Z"
                },
                "seven_day": {
                    "utilization": 33.4,
                    "resets_at": "2026-09-01T23:00:00Z"
                },
                "seven_day_opus": null,
                "extra_usage": {
                    "is_enabled": false,
                    "spend_limit_reached": false
                }
            }
        }))
        .unwrap();

        assert_eq!(parsed.subscription_type.as_deref(), Some("pro"));
        assert!(parsed.rate_limits_available);
        assert_eq!(parsed.windows.len(), 2);
        assert_eq!(parsed.windows[0].label, "5-hour");
        assert_eq!(parsed.windows[0].used_percent, 100);
        assert!(parsed.windows[0].global);
        assert_eq!(parsed.windows[1].used_percent, 33);
        assert!(!parsed.extra_usage_available);
    }

    /// Claude throttles its usage endpoint, so the unified rate-limit headers
    /// on each response must keep `/usage` current without dropping the
    /// endpoint's per-model windows or plan.
    #[test]
    fn claude_response_headers_update_known_usage() {
        let account = "claude-usage-header-test";
        let endpoint = parse_claude_account_rate_limits(&serde_json::json!({
            "subscription_type": "max",
            "rate_limits_available": true,
            "rate_limits": {
                "five_hour": {"utilization": 10, "resets_at": "2026-08-30T23:40:00Z"},
                "seven_day_opus": {"utilization": 50, "resets_at": "2026-09-01T23:00:00Z"}
            }
        }))
        .unwrap();
        remember_claude_usage(account, endpoint, true);
        let mut headers = reqwest::header::HeaderMap::new();
        for (name, value) in [
            ("anthropic-ratelimit-unified-5h-utilization", "0.42"),
            ("anthropic-ratelimit-unified-5h-reset", "1790000000"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.9"),
        ] {
            headers.insert(name, value.parse().unwrap());
        }
        record_claude_usage_headers(account, &headers);

        let known = known_claude_usage(account).unwrap().limits;
        let window = |label: &str| known.windows.iter().find(|w| w.label == label).unwrap();
        assert_eq!(known.subscription_type.as_deref(), Some("max"));
        assert_eq!(window("5-hour").used_percent, 42);
        assert_eq!(
            window("5-hour").resets_at,
            DateTime::from_timestamp(1_790_000_000, 0)
        );
        assert_eq!(window("Weekly").used_percent, 90);
        assert_eq!(window("Weekly · Opus").used_percent, 50);
    }
}
