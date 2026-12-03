mod anthropic_messages;
mod anthropic_threads;
mod antigravity_acp;
pub mod chat_stream;
#[cfg(feature = "claude")]
mod claude_connector;
#[cfg(feature = "claude")]
mod claude_model;
#[cfg(feature = "claude")]
mod claude_native_client;
#[cfg(feature = "claude")]
mod claude_subscription_protocol;
#[cfg(feature = "claude")]
mod claude_subscription_transport;
#[cfg(feature = "claude")]
mod claude_subscription_wire;
#[cfg(feature = "codex")]
mod codex_model;
mod model_turn;
mod openai_compatible;
/// Access-only adapter for the OpenCode Go subscription route. Model-only:
/// it resolves endpoint, credential, wire model, and the required routing
/// header, and owns no tool loop. Every other OpenCode route keeps the
/// compatibility path through the `opencode` CLI.
pub mod opencode_model;
pub use anthropic_messages::{
    ANTHROPIC_LABEL, AnthropicMessagesProvider, SEND_USER_MESSAGE_TOOL, context_window_tokens,
    messages_endpoint,
};
pub use antigravity_acp::{AntigravitySteer, run_antigravity_chat_stream};
#[cfg(feature = "claude")]
pub use claude_model::{ClaudeModelProvider, claude_refusal_fallback_model};
#[cfg(feature = "codex")]
pub use codex_model::CodexModelProvider;

pub use chat_stream::{
    ChatGitCredential, ChatProviderAuth, ChatStreamEvent, ChatStreamRequest,
    ClaudeAccountRateLimits, ClaudeRateLimitWindow, CodexAccountRateLimits, CodexRateLimitWindow,
    LocalAgentPermission, ProviderErrorKind, ProviderStreamError, SteerAdmission,
    classify_provider_error, claude_native_account_verification_failed_recently,
    clear_claude_usage_cache, read_claude_account_rate_limits, read_claude_subscription_status,
    read_codex_account_rate_limits, read_codex_subscription_status, resolve_opencode_model,
    run_grok_local_chat_stream, run_muse_local_chat_stream, run_opencode_local_chat_stream,
};
pub use model_turn::{
    ModelCompactionResult, ModelFunctionCall, ModelInputAttachment, ModelMessage, ModelToolCall,
    ModelToolDefinition, ModelTurnRequest, ModelTurnResult, TurnRouting,
};
pub use openai_compatible::{
    MISTRAL_VIBE_ENDPOINT, MISTRAL_VIBE_KEY_ENV, MISTRAL_VIBE_MODEL, ModelGateway,
    OpenAiCompatibleProfile, OpenAiCompatibleProvider,
};

use std::collections::VecDeque;
use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc::UnboundedSender};

pub(crate) use crate::env::nonempty_var as nonempty_env;
use crate::runtime::{CostBasis, ProviderCallUsage};

/// Maximum silence while the session is waiting for model output, excluding
/// in-flight tools and human approval/interaction waits. The session watchdog
/// reports quiet providers before this deadline and accounts for host sleep.
/// Override with `BORG_PROVIDER_STALL_TIMEOUT_SECS`; `0` disables stall failure.
const PROVIDER_STALL_TIMEOUT_DEFAULT_SECS: u64 = 900;

/// Absolute wall-clock ceiling for a single provider call. This is deliberately
/// separate from the stall timeout: app-server streams can emit internal
/// progress indefinitely without producing a terminal model answer.
const PROVIDER_CALL_TIMEOUT_DEFAULT_SECS: u64 = 3600;
const PROVIDER_HTTP_ERROR_BODY_MAX_BYTES: usize = 64 * 1024;
const PROVIDER_HTTP_SUCCESS_BODY_MAX_BYTES: usize = 128 * 1024 * 1024;

pub fn provider_stall_timeout() -> Option<Duration> {
    provider_timeout_from_env(
        "BORG_PROVIDER_STALL_TIMEOUT_SECS",
        PROVIDER_STALL_TIMEOUT_DEFAULT_SECS,
    )
}

pub fn provider_call_timeout() -> Option<Duration> {
    provider_timeout_from_env(
        "BORG_PROVIDER_CALL_TIMEOUT_SECS",
        PROVIDER_CALL_TIMEOUT_DEFAULT_SECS,
    )
}

pub(crate) fn apply_provider_request_timeout(
    request: reqwest::RequestBuilder,
) -> reqwest::RequestBuilder {
    match provider_call_timeout() {
        Some(timeout) => request.timeout(timeout),
        None => request,
    }
}

fn provider_timeout_from_env(name: &str, default_secs: u64) -> Option<Duration> {
    match std::env::var(name) {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(0) => None,
            Ok(secs) => Some(Duration::from_secs(secs)),
            Err(error) => {
                tracing::warn!(
                    var = name,
                    %error,
                    "invalid provider timeout environment value; using default"
                );
                Some(Duration::from_secs(default_secs))
            }
        },
        Err(_) => Some(Duration::from_secs(default_secs)),
    }
}

pub(crate) async fn read_provider_error_response_text(
    response: reqwest::Response,
) -> Result<String> {
    let event_stream = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .trim()
                .to_ascii_lowercase()
                .starts_with("text/event-stream")
        });
    let body = read_provider_response_text_with_limit(
        response,
        "provider error response",
        PROVIDER_HTTP_ERROR_BODY_MAX_BYTES,
    )
    .await?;
    Ok(if event_stream {
        event_stream_error_text(&body)
    } else {
        body
    })
}

/// The reason out of an error that arrived in the format the success path uses.
///
/// These lanes ask for `text/event-stream`, so a refusal can come back as events
/// rather than as a JSON body. Reading that as plain text keeps only `data:`
/// lines and loses the reason inside them, which is how a provider that answered
/// clearly gets recorded as having said nothing at all. Every event carrying an
/// error contributes its message; a stream with none of them is returned as it
/// arrived, so nothing is hidden by this reading.
fn event_stream_error_text(body: &str) -> String {
    let mut reasons: Vec<String> = Vec::new();
    for line in body.lines() {
        let Some(payload) = line.strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        let error = value.get("error").or_else(|| {
            value
                .pointer("/choices/0/delta/error")
                .or_else(|| value.pointer("/choices/0/error"))
        });
        let Some(error) = error else {
            continue;
        };
        let reason = ["message", "type", "code"]
            .into_iter()
            .find_map(|key| error.get(key).and_then(Value::as_str))
            .map(str::to_string)
            .or_else(|| (!error.is_null()).then(|| error.to_string()));
        if let Some(reason) = reason
            && !reasons.contains(&reason)
        {
            reasons.push(reason);
        }
    }
    if reasons.is_empty() {
        body.trim().to_string()
    } else {
        reasons.join("; ")
    }
}

pub(crate) async fn read_provider_success_response_text(
    response: reqwest::Response,
) -> Result<String> {
    read_provider_response_text_with_limit(
        response,
        "provider response",
        PROVIDER_HTTP_SUCCESS_BODY_MAX_BYTES,
    )
    .await
}

async fn read_provider_response_text_with_limit(
    mut response: reqwest::Response,
    label: &'static str,
    max_bytes: usize,
) -> Result<String> {
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        bail!("{label} exceeded {max_bytes} byte limit");
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if provider_response_body_would_exceed_limit(bytes.len(), chunk.len(), max_bytes) {
            bail!("{label} exceeded {max_bytes} byte limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(&error.into_bytes()).into_owned()))
}

fn provider_response_body_would_exceed_limit(
    current_len: usize,
    next_len: usize,
    max_bytes: usize,
) -> bool {
    current_len.saturating_add(next_len) > max_bytes
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChatCompletionResponseFormat {
    JsonObject,
    JsonSchema,
}

pub(crate) fn chat_completion_response_format(
    schema: &Value,
    format: ChatCompletionResponseFormat,
) -> Value {
    match format {
        ChatCompletionResponseFormat::JsonObject => json!({ "type": "json_object" }),
        ChatCompletionResponseFormat::JsonSchema => json!({
            "type": "json_schema",
            "json_schema": {
                "name": "borg_response",
                "strict": true,
                "schema": schema,
            },
        }),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StructuredOutputDialect {
    FlexibleJson,
    StrictObjects,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderProgressStream {
    Stdout,
    Stderr,
}

/// A live signal from a running provider call. Byte chunks (Stdout /
/// Stderr) are buffered into the attempt's stored stdout/stderr; narration
/// and tool events are forwarded directly into `stream_events` with owner
/// `RunAttempt` so the run timeline shows the same action feed shape chat
/// persists for `ChatMessage`-owned events.
#[derive(Debug, Clone)]
pub enum ProviderProgress {
    Bytes {
        stream: ProviderProgressStream,
        chunk: Vec<u8>,
    },
    Narration {
        text: String,
    },
    ToolCallGenerating {
        id: Option<String>,
    },
    ToolCallInputDelta {
        id: Option<String>,
    },
    ToolCallStarted {
        id: String,
        name: String,
        input: Value,
    },
    ToolCallAction {
        id: Option<String>,
        action: String,
    },
    ToolCallCompleted {
        tool_use_id: String,
        output: String,
        is_error: bool,
        input: Option<Value>,
    },
    ProviderEvent {
        kind: String,
        payload: Value,
        raw_payload: Box<Option<Value>>,
        stream_channel: Option<String>,
        content_text: Option<String>,
        provider_item_id: Option<String>,
        tool_use_id: Option<String>,
        tool_name: Option<String>,
        model: Option<String>,
        effort: Option<String>,
    },
}

#[derive(Default)]
pub(super) struct StreamedToolAction {
    offset: usize,
    depth: usize,
    string_start: Option<usize>,
    escaped: bool,
    expecting_key: bool,
    action_key: bool,
    action_value: bool,
    finished: bool,
    action: Option<String>,
}

impl StreamedToolAction {
    // Input is the accumulated argument stream. Scan each byte once, including
    // large values preceding action, without interpreting nested action fields.
    pub(super) fn observe(&mut self, arguments: &str) -> Option<String> {
        if self.finished {
            return self.action.clone();
        }
        for (offset, byte) in arguments.bytes().enumerate().skip(self.offset) {
            self.offset = offset + 1;
            if let Some(start) = self.string_start {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.string_start = None;
                    if self.depth == 1 && self.expecting_key {
                        self.action_key =
                            serde_json::from_str::<String>(&arguments[start..self.offset])
                                .is_ok_and(|key| key == "action");
                        self.expecting_key = false;
                    } else if self.depth == 1 && self.action_value {
                        self.finished = true;
                        self.action =
                            serde_json::from_str::<String>(&arguments[start..self.offset])
                                .ok()
                                .map(|action| action.trim().to_string())
                                .filter(|action| {
                                    !action.is_empty() && action.chars().count() <= 64
                                });
                        return self.action.clone();
                    }
                }
                continue;
            }
            match byte {
                b'"' => self.string_start = Some(offset),
                b'{' | b'[' => {
                    self.depth += 1;
                    if self.depth == 1 {
                        if byte != b'{' {
                            self.finished = true;
                            return None;
                        }
                        self.expecting_key = true;
                    }
                }
                b'}' | b']' => {
                    self.depth = self.depth.saturating_sub(1);
                    if self.depth == 0 {
                        self.finished = true;
                        return None;
                    }
                }
                b':' if self.depth == 1 => self.action_value = self.action_key,
                b',' if self.depth == 1 => {
                    self.expecting_key = true;
                    self.action_key = false;
                    self.action_value = false;
                }
                _ => {}
            }
        }
        None
    }
}

impl ProviderProgress {
    pub fn stdout(chunk: Vec<u8>) -> Self {
        Self::Bytes {
            stream: ProviderProgressStream::Stdout,
            chunk,
        }
    }
    pub fn stderr(chunk: Vec<u8>) -> Self {
        Self::Bytes {
            stream: ProviderProgressStream::Stderr,
            chunk,
        }
    }
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn as_any(&self) -> &dyn std::any::Any;
    /// Make a structured JSON call. If `session_id` is Some, the provider
    /// should resume that conversation (multi-turn) rather than starting fresh.
    async fn structured_call_with_progress(
        &self,
        prompt: &str,
        schema: &Value,
        session_id: Option<&str>,
        progress: Option<UnboundedSender<ProviderProgress>>,
    ) -> std::result::Result<ProviderCallResult, ProviderCallError>;
    async fn structured_call(
        &self,
        prompt: &str,
        schema: &Value,
        session_id: Option<&str>,
    ) -> std::result::Result<ProviderCallResult, ProviderCallError> {
        self.structured_call_with_progress(prompt, schema, session_id, None)
            .await
    }
    async fn freeform_call_with_progress(
        &self,
        prompt: &str,
        session_id: Option<&str>,
        progress: Option<UnboundedSender<ProviderProgress>>,
    ) -> std::result::Result<ProviderCallResult, ProviderCallError> {
        self.structured_call_with_progress(
            prompt,
            &serde_json::json!({ "type": "string" }),
            session_id,
            progress,
        )
        .await
    }
    async fn freeform_call(
        &self,
        prompt: &str,
        session_id: Option<&str>,
    ) -> std::result::Result<ProviderCallResult, ProviderCallError> {
        self.freeform_call_with_progress(prompt, session_id, None)
            .await
    }
    fn label(&self) -> &'static str;
    fn structured_output_dialect(&self) -> StructuredOutputDialect;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ProviderInvocation {
    pub provider_label: String,
    pub executable: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ProviderAttemptTrace {
    pub invocation: ProviderInvocation,
    pub exit_status: Option<i32>,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
}

#[derive(Debug, Clone)]
pub struct ProviderCallResult {
    pub value: Value,
    pub raw_response: Value,
    pub usage: ProviderCallUsage,
    pub trace: ProviderAttemptTrace,
    /// The backend's conversation / session identifier, if the
    /// provider surfaced one. Callers (the stage runner) persist it
    /// and pass it back via `structured_call_with_progress`'s
    /// `session_id` arg on the next turn, letting the backend
    /// reuse its server-side context (prompt cache, tool history,
    /// reasoning chain) instead of rebuilding from scratch.
    pub session_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ProviderCallError {
    pub message: String,
    pub trace: Box<ProviderAttemptTrace>,
    pub session_id: Option<String>,
    /// Why the call failed, decided while the transport error was still in
    /// hand.
    ///
    /// This type flattens its cause into `message` and has no `source()`, so
    /// without this field a dropped connection on the native path arrives at
    /// the retry decision as prose and has to be guessed at. `Unknown` keeps
    /// that guess as the fallback for failures that were only ever text.
    pub kind: crate::provider::chat_stream::ProviderErrorKind,
}

impl fmt::Display for ProviderCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl StdError for ProviderCallError {}

impl ProviderCallError {
    fn new(message: impl Into<String>, trace: ProviderAttemptTrace) -> Self {
        Self {
            message: message.into(),
            trace: Box::new(trace),
            session_id: None,
            kind: crate::provider::chat_stream::ProviderErrorKind::Unknown,
        }
    }

    /// Record a failure whose transport cause is still available, so the retry
    /// decision reads the classification instead of re-deriving it from the
    /// formatted message.
    pub fn from_transport(
        error: &reqwest::Error,
        message: impl Into<String>,
        trace: ProviderAttemptTrace,
    ) -> Self {
        Self {
            kind: crate::provider::chat_stream::ProviderErrorKind::from_transport(error),
            ..Self::new(message, trace)
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct MockProvider {
    responses: Arc<Mutex<VecDeque<MockResponse>>>,
}

impl MockProvider {
    pub fn new(responses: Vec<Value>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(VecDeque::from(
                responses
                    .into_iter()
                    .map(MockResponse::Value)
                    .collect::<Vec<_>>(),
            ))),
        }
    }

    pub fn scripted(responses: Vec<MockResponse>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(VecDeque::from(responses))),
        }
    }
}

#[derive(Debug, Clone)]
pub enum MockResponse {
    Value(Value),
    Failure(String),
}

#[async_trait]
impl Provider for MockProvider {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    async fn structured_call_with_progress(
        &self,
        _prompt: &str,
        _schema: &Value,
        _session_id: Option<&str>,
        _progress: Option<UnboundedSender<ProviderProgress>>,
    ) -> std::result::Result<ProviderCallResult, ProviderCallError> {
        match self.responses.lock().await.pop_front().ok_or_else(|| {
            ProviderCallError::new(
                "mock provider ran out of responses",
                ProviderAttemptTrace {
                    invocation: ProviderInvocation {
                        provider_label: self.label().to_string(),
                        executable: "mock".to_string(),
                        args: Vec::new(),
                        cwd: None,
                        model: None,
                        effort: None,
                    },
                    exit_status: None,
                    stdout: String::new(),
                    stderr: String::new(),
                },
            )
        })? {
            MockResponse::Value(value) => {
                let stdout = serde_json::to_string_pretty(&value).unwrap_or_else(|error| {
                    tracing::warn!(
                        %error,
                        "failed to serialize mock provider value for trace stdout; using compact JSON"
                    );
                    value.to_string()
                });
                Ok(ProviderCallResult {
                    raw_response: value.clone(),
                    value,
                    usage: ProviderCallUsage::default(),
                    session_id: None,
                    trace: ProviderAttemptTrace {
                        invocation: ProviderInvocation {
                            provider_label: self.label().to_string(),
                            executable: "mock".to_string(),
                            args: Vec::new(),
                            cwd: None,
                            model: None,
                            effort: None,
                        },
                        exit_status: Some(0),
                        stdout,
                        stderr: String::new(),
                    },
                })
            }
            MockResponse::Failure(message) => Err(ProviderCallError::new(
                message.clone(),
                ProviderAttemptTrace {
                    invocation: ProviderInvocation {
                        provider_label: self.label().to_string(),
                        executable: "mock".to_string(),
                        args: Vec::new(),
                        cwd: None,
                        model: None,
                        effort: None,
                    },
                    exit_status: Some(1),
                    stdout: String::new(),
                    stderr: message,
                },
            )),
        }
    }

    async fn freeform_call_with_progress(
        &self,
        _prompt: &str,
        _session_id: Option<&str>,
        _progress: Option<UnboundedSender<ProviderProgress>>,
    ) -> std::result::Result<ProviderCallResult, ProviderCallError> {
        let result = self
            .structured_call_with_progress("", &serde_json::json!({ "type": "string" }), None, None)
            .await?;
        let text = match &result.value {
            Value::String(text) => text.clone(),
            other => serde_json::to_string_pretty(other)
                .expect("serializing serde_json::Value for mock provider text should not fail"),
        };
        Ok(ProviderCallResult {
            value: Value::String(text.clone()),
            raw_response: serde_json::json!({ "text": text }),
            ..result
        })
    }

    fn label(&self) -> &'static str {
        "mock"
    }

    fn structured_output_dialect(&self) -> StructuredOutputDialect {
        StructuredOutputDialect::FlexibleJson
    }
}

pub use crate::CLAUDE_SELECTABLE_MODELS;
pub const CLAUDE_DEFAULT_MODEL: &str = crate::CLAUDE_MODEL_CATALOG.default_model;

pub fn default_model_for_backend(backend: &str) -> Option<String> {
    match backend {
        "claude" => Some(CLAUDE_DEFAULT_MODEL.to_string()),
        "codex" => Some(crate::codex_product_model().to_string()),
        "openrouter" => Some("deepseek/deepseek-v4-flash".to_string()),
        "openai-compatible" => Some("openai-compatible-model".to_string()),
        _ => None,
    }
}

pub fn default_effort_for_backend(backend: &str) -> Option<String> {
    match backend {
        "claude" => Some(crate::claude_default_effort().to_string()),
        "codex" => Some(crate::codex_default_effort().to_string()),
        "openrouter" | "openai-compatible" => Some("medium".to_string()),
        _ => None,
    }
}

pub(crate) fn extract_chat_completions_usage(
    raw: &Value,
    duration_ms: u64,
    cost_microusd: Option<u64>,
) -> ProviderCallUsage {
    let usage = raw.get("usage").unwrap_or(&Value::Null);
    let prompt_tokens = usage
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            usage
                .get("prompt_cache_hit_tokens")
                .and_then(Value::as_u64)
                .zip(
                    usage
                        .get("prompt_cache_miss_tokens")
                        .and_then(Value::as_u64),
                )
                .map(|(hit, miss)| hit.saturating_add(miss))
        })
        .unwrap_or_default();
    let output_tokens = usage
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let native_cache_miss_tokens = usage
        .get("prompt_cache_miss_tokens")
        .and_then(Value::as_u64);
    let cached_input_tokens = usage
        .get("prompt_cache_hit_tokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            usage
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
        })
        .unwrap_or_default()
        .min(prompt_tokens);
    let cache_creation_input_tokens = usage
        .get("prompt_cache_write_tokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            usage
                .pointer("/prompt_tokens_details/cache_write_tokens")
                .and_then(Value::as_u64)
        })
        .or_else(|| usage.get("cache_write_tokens").and_then(Value::as_u64))
        .or_else(|| {
            usage
                .get("cache_creation_input_tokens")
                .and_then(Value::as_u64)
        })
        .or_else(|| usage.get("cache_creation_tokens").and_then(Value::as_u64))
        .unwrap_or_default()
        .min(prompt_tokens.saturating_sub(cached_input_tokens));
    let uncached_prompt_tokens = native_cache_miss_tokens
        .unwrap_or_else(|| prompt_tokens.saturating_sub(cached_input_tokens));
    let input_tokens = uncached_prompt_tokens
        .saturating_sub(cache_creation_input_tokens)
        .min(
            prompt_tokens
                .saturating_sub(cached_input_tokens)
                .saturating_sub(cache_creation_input_tokens),
        );
    ProviderCallUsage {
        input_tokens,
        output_tokens,
        cached_input_tokens,
        cache_creation_input_tokens,
        total_tokens: usage
            .get("total_tokens")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| prompt_tokens.saturating_add(output_tokens)),
        context_tokens: None,
        context_window_tokens: None,
        duration_ms,
        cost_microusd,
        cost_basis: if cost_microusd.is_some() {
            CostBasis::ProviderReported
        } else {
            CostBasis::Unavailable
        },
    }
}

/// The output budget one prompt-cache refresh asks for.
///
/// A refresh re-sends the previous request unchanged except for this cap, so
/// the provider recognises the same cached prefix and resets its expiry while
/// billing a cache read instead of a full prompt. The cap is per route rather
/// than a constant because "one output token" is not universally accepted: a
/// non-reasoning chat-completions route takes a literal `1`, while any
/// reasoning model spends the budget on reasoning tokens before it can stop,
/// and rejects or wastes a cap below [`MIN_REASONING_OUTPUT_TOKENS`]. Routes
/// that cannot express a minimal budget at all must report themselves
/// ineligible rather than send a full-budget request and call it warming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptCacheRefresh {
    pub max_output_tokens: u64,
}

impl PromptCacheRefresh {
    /// A non-reasoning chat-completions route honours a literal one token.
    pub const ONE_TOKEN: Self = Self {
        max_output_tokens: 1,
    };

    /// The smallest budget a reasoning model accepts, on the Responses API and
    /// on chat completions alike. Reasoning tokens count against the cap, so
    /// it still bounds what a refresh can spend.
    pub const REASONING_FLOOR: Self = Self {
        max_output_tokens: MIN_REASONING_OUTPUT_TOKENS,
    };
}

/// A reasoning model rejects or wastes an output cap below this.
pub const MIN_REASONING_OUTPUT_TOKENS: u64 = 16;

/// Estimate the extra API-equivalent cost of reprocessing tokens that would
/// otherwise have been served from OpenAI's prompt cache.
pub fn estimate_cache_miss_microusd(
    provider: Option<&str>,
    model: &str,
    missed_tokens: u64,
) -> Option<u64> {
    let pricing = model_pricing(provider, model)?;
    Some(microusd_for_tokens(
        missed_tokens,
        pricing
            .input_microusd_per_million
            .saturating_sub(pricing.cached_input_microusd_per_million),
    ))
}

/// Estimate what re-reading a cached prompt of `prompt_tokens` costs, plus an
/// upper bound on `output_tokens` of generated output.
///
/// This is the price of one prompt-cache refresh, and it is charged at the
/// model's real output rate. Output costs several times input, so pricing the
/// allowance as input understated every refresh -- by a small absolute amount,
/// but in the direction that makes Borg warm more often than the economics
/// justify, which is the wrong way for an error about someone else's money to
/// point. The long-context multiplier is deliberately not applied to output:
/// the threshold it keys on is a property of the prompt. Returns `None` when
/// the model's prices are unknown, which is what makes a route report honestly
/// ineligible instead of guessing.
pub fn estimate_prompt_cache_refresh_microusd(
    provider: Option<&str>,
    model: &str,
    prompt_tokens: u64,
    output_tokens: u64,
) -> Option<u64> {
    let pricing = model_pricing(provider, model)?;
    let cached_rate = pricing.cached_input_microusd_per_million;
    Some(
        microusd_for_tokens(prompt_tokens, cached_rate).saturating_add(microusd_for_tokens(
            output_tokens,
            pricing.output_microusd_per_million,
        )),
    )
}

/// How long the provider keeps the prompt cache entry a request writes.
///
/// Only models whose vendor documents a lifetime appear here, because this
/// value decides when Borg spends a user's money on a refresh. Anthropic sells
/// an explicit retention. OpenAI retention depends on the authenticated route
/// and request options: Codex subscriptions retain cache indefinitely, while
/// API retention is separate. Its models return `None` here rather than
/// inventing a model-only TTL; route policy decides refresh eligibility.
pub fn prompt_cache_lifetime(model: &str) -> Option<Duration> {
    let normalized = model.trim().to_ascii_lowercase();
    // Matched by prefix because Anthropic ships both the bare id and dated
    // snapshots of the same model, which share a retention policy.
    normalized
        .starts_with("claude-")
        .then(|| Duration::from_secs(ANTHROPIC_PROMPT_CACHE_SECONDS))
}

/// Anthropic's default prompt cache retention. The one-hour tier has to be
/// bought per request, and Borg never asks for it, so the short tier is the
/// only one a Borg request can actually write.
const ANTHROPIC_PROMPT_CACHE_SECONDS: u64 = 300;

fn microusd_for_tokens(tokens: u64, microusd_per_million: u64) -> u64 {
    let numerator = u128::from(tokens).saturating_mul(u128::from(microusd_per_million));
    u64::try_from((numerator + 500_000) / 1_000_000).unwrap_or(u64::MAX)
}

fn provider_cost_usd_to_microusd(cost_usd: f64) -> Option<u64> {
    if !cost_usd.is_finite() || cost_usd < 0.0 {
        return None;
    }
    let cost_microusd = (cost_usd * 1_000_000.0).round();
    if !cost_microusd.is_finite() || cost_microusd > u64::MAX as f64 {
        return None;
    }
    Some(cost_microusd as u64)
}

struct ModelPricing {
    input_microusd_per_million: u64,
    cached_input_microusd_per_million: u64,
    output_microusd_per_million: u64,
}

/// The published price of `model`, from the shared models.dev catalog.
///
/// Borg used to carry a hand-written table here that knew two model ids, one of
/// them obsolete, so warming and cost estimates were effectively limited to one
/// route. The catalog Borg already downloads for context windows states the
/// prices, so there is one source and no second copy to rot. A model the catalog
/// omits has no price, and every estimate that needs one stays unavailable
/// rather than guessed.
///
/// The catalog quotes one rate per model, so a vendor long-context surcharge is
/// not modelled. That makes an estimate past such a threshold conservative,
/// which is the safe direction for a decision about spending.
fn model_pricing(provider: Option<&str>, model: &str) -> Option<ModelPricing> {
    let price = opencode_model::catalog_pricing(provider, model)?;
    Some(ModelPricing {
        input_microusd_per_million: price.input_microusd_per_million,
        cached_input_microusd_per_million: price.cached_input_microusd_per_million,
        output_microusd_per_million: price.output_microusd_per_million,
    })
}

pub(crate) fn parse_chat_completion_json_text(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if let Some(value) = parse_any_json_value_or_sanitized(trimmed) {
        return Some(value);
    }
    if let Some(fenced) = extract_fenced_json(trimmed)
        && let Some(value) = parse_any_json_value_or_sanitized(fenced)
    {
        return Some(value);
    }
    parse_balanced_json_candidates(trimmed)
}

fn parse_any_json_value_or_sanitized(text: &str) -> Option<Value> {
    serde_json::from_str::<Value>(text).ok().or_else(|| {
        sanitize_json_control_chars(text)
            .as_deref()
            .and_then(|sanitized| serde_json::from_str::<Value>(sanitized).ok())
    })
}

pub(crate) fn truncate_provider_text(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let truncated: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        text.to_string()
    }
}

fn extract_fenced_json(text: &str) -> Option<&str> {
    next_fenced_block(text, 0).map(|(block, _)| block)
}

fn next_fenced_block(text: &str, search_from: usize) -> Option<(&str, usize)> {
    let tail = text.get(search_from..)?;
    let fence_start = tail.find("```")?;
    let content_start = search_from + fence_start + 3;
    let raw_rest = &text[content_start..];
    let rest = strip_json_fence_prefix(raw_rest);
    let skipped_prefix_len = raw_rest.len() - rest.len();
    let fence_end = rest.find("```")?;
    let next_search_from = content_start + skipped_prefix_len + fence_end + 3;
    Some((rest[..fence_end].trim(), next_search_from))
}

fn strip_json_fence_prefix(rest: &str) -> &str {
    let rest = rest
        .strip_prefix("json")
        .or_else(|| rest.strip_prefix("JSON"))
        .unwrap_or(rest);
    rest.strip_prefix('\n').unwrap_or(rest)
}

fn sanitize_json_control_chars(text: &str) -> Option<String> {
    text.chars().any(is_json_control_char).then(|| {
        text.chars()
            .map(|character| {
                if is_json_control_char(character) {
                    ' '
                } else {
                    character
                }
            })
            .collect()
    })
}

fn is_json_control_char(character: char) -> bool {
    character <= '\u{001f}'
}

fn parse_balanced_json_candidates(text: &str) -> Option<Value> {
    for (start, byte) in text.as_bytes().iter().enumerate() {
        if !b"{[".contains(byte) {
            continue;
        }
        let Some(candidate) = extract_balanced_json_from_start(text, start) else {
            continue;
        };
        if let Some(value) = parse_any_json_value_or_sanitized(candidate) {
            return Some(value);
        }
    }
    None
}

fn extract_balanced_json_from_start(text: &str, start: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    let opening = *bytes.get(start)?;
    if opening != b'{' && opening != b'[' {
        return None;
    }
    let closing = if opening == b'{' { b'}' } else { b']' };
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (offset, byte) in bytes[start..].iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
                continue;
            }
            match *byte {
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }

        match *byte {
            b'"' => in_string = true,
            byte if byte == opening => depth += 1,
            byte if byte == closing => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let end = start + offset + 1;
                    return text.get(start..end);
                }
            }
            _ => {}
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        CLAUDE_DEFAULT_MODEL, CLAUDE_SELECTABLE_MODELS, PROVIDER_HTTP_ERROR_BODY_MAX_BYTES,
        extract_chat_completions_usage, microusd_for_tokens, parse_chat_completion_json_text,
        provider_cost_usd_to_microusd, provider_response_body_would_exceed_limit,
        truncate_provider_text,
    };

    #[test]
    fn action_stream_handles_fragmentation_and_ignores_nested_or_quoted_decoys() {
        for prefix in [
            "{".to_string(),
            format!(
                r#"{{"body":"{}","nested":[{{"action":"wrong"}}],"number":42,"#,
                "é\\\"action\\\"".repeat(1024)
            ),
        ] {
            let input = format!(r#"{prefix}"action":"edit \u0066iles","body":"unfinished"#);
            let boundary = input.rfind(r#"","body":"#).unwrap() + 1;
            let mut parser = super::StreamedToolAction::default();
            for (index, character) in input.char_indices() {
                let end = index + character.len_utf8();
                let action = parser.observe(&input[..end]);
                assert_eq!(action.as_deref(), (end >= boundary).then_some("edit files"));
            }
        }
        for input in [
            r#"{"action":null}"#,
            r#"{"action":42}"#,
            r#"{"action":""}"#,
            r#"{"body":"action","nested":{"action":"wrong"}}"#,
        ] {
            assert_eq!(super::StreamedToolAction::default().observe(input), None);
        }
    }

    #[test]
    fn provider_error_body_limit_allows_exact_boundary() {
        assert!(!provider_response_body_would_exceed_limit(
            PROVIDER_HTTP_ERROR_BODY_MAX_BYTES - 1,
            1,
            PROVIDER_HTTP_ERROR_BODY_MAX_BYTES,
        ));
        assert!(provider_response_body_would_exceed_limit(
            PROVIDER_HTTP_ERROR_BODY_MAX_BYTES,
            1,
            PROVIDER_HTTP_ERROR_BODY_MAX_BYTES,
        ));
    }

    #[test]
    fn token_cost_estimate_saturates_when_rounded_cost_exceeds_u64() {
        assert_eq!(microusd_for_tokens(u64::MAX, u64::MAX), u64::MAX);
    }

    #[test]
    fn provider_reported_cost_usd_conversion_rejects_invalid_values() {
        assert_eq!(provider_cost_usd_to_microusd(0.001234), Some(1234));
        assert_eq!(provider_cost_usd_to_microusd(-0.01), None);
        assert_eq!(provider_cost_usd_to_microusd(f64::NAN), None);
        assert_eq!(provider_cost_usd_to_microusd(f64::INFINITY), None);
        assert_eq!(provider_cost_usd_to_microusd(f64::MAX), None);
    }

    #[test]
    fn chat_completions_usage_extracts_tokens_and_provider_cost() {
        let raw = json!({
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 25,
                "total_tokens": 130,
                "prompt_tokens_details": {
                    "cached_tokens": 40,
                    "cache_write_tokens": 10
                }
            }
        });

        let usage = extract_chat_completions_usage(&raw, 250, Some(1234));

        assert_eq!(usage.input_tokens, 50);
        assert_eq!(usage.output_tokens, 25);
        assert_eq!(usage.cached_input_tokens, 40);
        assert_eq!(usage.cache_creation_input_tokens, 10);
        assert_eq!(usage.total_tokens, 130);
        assert_eq!(usage.duration_ms, 250);
        assert_eq!(usage.cost_microusd, Some(1234));
    }

    #[test]
    fn deepseek_chat_usage_extracts_native_cache_hit_and_miss_fields() {
        let raw = json!({
            "usage": {
                "prompt_tokens": 100,
                "prompt_cache_hit_tokens": 64,
                "prompt_cache_miss_tokens": 36,
                "prompt_tokens_details": { "cached_tokens": 0 },
                "completion_tokens": 25
            }
        });

        let usage = extract_chat_completions_usage(&raw, 0, None);

        assert_eq!(usage.input_tokens, 36);
        assert_eq!(usage.cached_input_tokens, 64);
        assert_eq!(usage.cache_creation_input_tokens, 0);
        assert_eq!(usage.total_tokens, 125);
    }

    #[test]
    fn chat_completion_json_text_parses_fenced_and_balanced_json() {
        assert_eq!(
            parse_chat_completion_json_text("```json\n{\"ok\":true}\n```").unwrap(),
            json!({ "ok": true })
        );
        assert_eq!(
            parse_chat_completion_json_text("```\n{\"ok\":true}\n```").unwrap(),
            json!({ "ok": true })
        );
        assert_eq!(
            parse_chat_completion_json_text("Answer: {\"ok\":true} trailing").unwrap(),
            json!({ "ok": true })
        );
        assert_eq!(
            parse_chat_completion_json_text(
                "{\"arguments\":{\"facts\":[{\"text\":\"cut\n\n{\"arguments\":{\"facts\":[]}}"
            )
            .unwrap(),
            json!({ "arguments": { "facts": [] } })
        );
        assert_eq!(
            parse_chat_completion_json_text("{\"text\":\"line one\nline two\"}").unwrap(),
            json!({ "text": "line one line two" })
        );
        assert_eq!(
            parse_chat_completion_json_text("\"plain json string\"").unwrap(),
            json!("plain json string")
        );
    }

    #[test]
    fn provider_text_truncation_preserves_utf8_boundaries() {
        assert_eq!(truncate_provider_text("abé", 2), "ab...");
        assert_eq!(truncate_provider_text("é", 1), "é");
        assert_eq!(truncate_provider_text("éx", 1), "é...");
    }

    #[test]
    fn claude_catalog_contains_only_current_selectable_models() {
        assert_eq!(
            CLAUDE_SELECTABLE_MODELS,
            [
                ("claude-opus-5-5", "Opus 5.5"),
                ("claude-sonnet-5-5", "Sonnet 5.5"),
                ("claude-haiku-5-5", "Haiku 5.5"),
                ("claude-fable-5-2", "Fable 5.2"),
            ]
        );
        assert!(
            CLAUDE_SELECTABLE_MODELS
                .iter()
                .any(|(model, _)| *model == CLAUDE_DEFAULT_MODEL)
        );
    }
}
