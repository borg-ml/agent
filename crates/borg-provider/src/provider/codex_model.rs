//! OpenAI model access for ChatGPT subscriptions and explicitly selected API
//! billing. Borg owns the conversation and tools in both modes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use borg_core::{CostBasis, ModelProviderState, ProviderCallUsage};
use futures::StreamExt;
use reqwest::cookie::{CookieStore, Jar};
use reqwest::header::HeaderValue;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::UnboundedSender;

use super::{
    ModelCompactionResult, ModelGateway, ModelMessage, ModelToolCall, ModelTurnRequest,
    ModelTurnResult, PromptCacheRefresh, ProviderAttemptTrace, ProviderCallError,
    ProviderInvocation, ProviderProgress, ProviderProgressStream, StreamedToolAction,
    apply_provider_request_timeout, read_provider_error_response_text,
};

const ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
const API_ENDPOINT: &str = "https://api.openai.com/v1/responses";
/// Issued on a turn's first response and replayed for the rest of the turn.
const TURN_STATE_HEADER: &str = "x-codex-turn-state";
const MODELS_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/models";
const CODEX_VERSION_ENDPOINT: &str = "https://registry.npmjs.org/@openai/codex/latest";
const CATALOG_CLIENT_VERSION_FALLBACK: &str = "0.159.0";
const CATALOG_CACHE_TTL: Duration = Duration::from_secs(300);
const MAX_STREAM_BYTES: usize = 128 * 1024 * 1024;
const MAX_EVENT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
struct RoutingCookies(Jar);

impl CookieStore for RoutingCookies {
    fn set_cookies(&self, headers: &mut dyn Iterator<Item = &HeaderValue>, url: &reqwest::Url) {
        if url.scheme() != "https" || url.host_str() != Some("chatgpt.com") {
            return;
        }
        let mut allowed = headers.filter(|header| {
            header.as_bytes().len() <= 4096
                && header
                    .to_str()
                    .ok()
                    .and_then(|value| value.split_once('='))
                    .is_some_and(|(name, _)| {
                        let name = name.trim();
                        matches!(
                            name,
                            "__cf_bm"
                                | "__cflb"
                                | "__cfruid"
                                | "__cfseq"
                                | "__cfwaitingroom"
                                | "__oailb"
                                | "_cfuvid"
                                | "cf_clearance"
                                | "cf_ob_info"
                                | "cf_use_ob"
                        ) || (name.len() <= 128 && name.starts_with("cf_chl_"))
                    })
        });
        self.0.set_cookies(&mut allowed, url);
    }

    fn cookies(&self, url: &reqwest::Url) -> Option<HeaderValue> {
        if url.scheme() != "https" || url.host_str() != Some("chatgpt.com") {
            return None;
        }
        let mut header = self.0.cookies(url)?;
        header.set_sensitive(true);
        Some(header)
    }
}

fn model_http_client(account: &str) -> Result<reqwest::Client> {
    // No bearer token is kept in client defaults. Each account gets its own
    // connection pool and infrastructure-only cookies, including __oailb.
    static CLIENTS: OnceLock<Mutex<Vec<(String, reqwest::Client)>>> = OnceLock::new();
    let mut clients = CLIENTS
        .get_or_init(Mutex::default)
        .lock()
        .map_err(|_| anyhow::anyhow!("Codex HTTP client cache unavailable"))?;
    if let Some((_, client)) = clients.iter().find(|(identity, _)| identity == account) {
        return Ok(client.clone());
    }
    let client = reqwest::Client::builder()
        .tcp_nodelay(true)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(30))
        .http2_keep_alive_interval(Duration::from_secs(30))
        .http2_keep_alive_while_idle(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(30))
        .cookie_provider(Arc::new(RoutingCookies::default()))
        .build()?;
    if clients.len() == 32 {
        clients.remove(0);
    }
    clients.push((account.to_owned(), client.clone()));
    Ok(client)
}

pub struct CodexModelProvider {
    pub model: String,
    pub effort: String,
}

#[derive(Clone, Deserialize)]
struct ModelCapabilities {
    slug: String,
    supported_reasoning_levels: Vec<ReasoningLevel>,
    #[serde(default)]
    use_responses_lite: bool,
    #[serde(default = "default_true")]
    supports_reasoning_summary_parameter: bool,
    #[serde(default)]
    support_verbosity: bool,
    #[serde(default)]
    default_verbosity: Option<String>,
    #[serde(default)]
    supports_reasoning_effort_updates: bool,
    #[serde(default)]
    service_tiers: Vec<ServiceTier>,
    #[serde(default)]
    additional_speed_tiers: Vec<String>,
    context_window: Option<u64>,
    max_context_window: Option<u64>,
    #[serde(default = "default_context_percent")]
    effective_context_window_percent: u64,
}

#[derive(Clone, Deserialize)]
struct ReasoningLevel {
    effort: String,
}

#[derive(Clone, Deserialize)]
struct ServiceTier {
    id: String,
}

// This is the wire protocol's default when the catalog omits the field.
fn default_context_percent() -> u64 {
    95
}

fn default_true() -> bool {
    true
}

impl ModelCapabilities {
    fn supports_fast(&self) -> bool {
        self.service_tiers.iter().any(|tier| tier.id == "priority")
            || self
                .additional_speed_tiers
                .iter()
                .any(|tier| tier == "fast")
    }

    fn supports_ultrafast(&self) -> bool {
        self.service_tiers.iter().any(|tier| tier.id == "ultrafast")
            || self
                .additional_speed_tiers
                .iter()
                .any(|tier| tier == "ultrafast")
    }

    fn usable_context_window(&self) -> Result<u64> {
        let window = self
            .context_window
            .or(self.max_context_window)
            .filter(|window| *window > 0)
            .context("Codex model catalog omitted the context window")?;
        ensure!(
            (1..=100).contains(&self.effective_context_window_percent),
            "Codex model catalog returned an invalid usable context percentage"
        );
        let usable = u128::from(window) * u128::from(self.effective_context_window_percent) / 100;
        ensure!(
            usable > 0,
            "Codex model catalog returned an empty usable context window"
        );
        Ok(usable as u64)
    }
}

struct CachedModels {
    account: String,
    fetched: Instant,
    models: Vec<ModelCapabilities>,
}

static MODELS: tokio::sync::Mutex<Option<CachedModels>> = tokio::sync::Mutex::const_new(None);

// Never serialize or debug credentials. Native auth owns refresh-token persistence.
#[derive(Clone)]
struct SubscriptionAccess {
    token: String,
    account_id: String,
    /// The auth file these credentials were read from. Refresh writes back to
    /// this same file, so a controller-restored per-session bundle rotates in
    /// place instead of falling back to the host-local selection.
    auth_file: Option<std::path::PathBuf>,
}

// Public stable-release metadata keeps new subscription models visible without
// depending on an installed Codex runtime. No credentials accompany this GET.
// When `blocking` is false, return the fallback/cached version immediately so
// first-turn TTFT never blocks on npmjs while refreshing in the background.
async fn catalog_client_version(client: &reqwest::Client, blocking: bool) -> String {
    static CACHE: OnceLock<tokio::sync::Mutex<Option<(Instant, String)>>> = OnceLock::new();
    let cache_mutex = CACHE.get_or_init(|| tokio::sync::Mutex::new(None));
    let mut cache = cache_mutex.lock().await;
    if let Some((checked, version)) = cache.as_ref()
        && checked.elapsed() < CATALOG_CACHE_TTL
    {
        return version.clone();
    }
    let previous = cache
        .as_ref()
        .map(|(_, version)| version.clone())
        .unwrap_or_else(|| CATALOG_CLIENT_VERSION_FALLBACK.to_owned());
    if !blocking {
        *cache = Some((Instant::now(), previous.clone()));
        drop(cache);
        let client = client.clone();
        let fallback = previous.clone();
        tokio::spawn(async move {
            match fetch_catalog_client_version(&client, CODEX_VERSION_ENDPOINT).await {
                Ok(version) if stable_version(&version) >= stable_version(&fallback) => {
                    *cache_mutex.lock().await = Some((Instant::now(), version));
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, "Codex version metadata unavailable; retaining compatible catalog version");
                }
            }
        });
        return previous;
    }
    let version = match fetch_catalog_client_version(client, CODEX_VERSION_ENDPOINT).await {
        Ok(version) if stable_version(&version) >= stable_version(&previous) => version,
        Ok(_) => previous,
        Err(error) => {
            tracing::warn!(%error, "Codex version metadata unavailable; retaining compatible catalog version");
            previous
        }
    };
    *cache = Some((Instant::now(), version.clone()));
    version
}

fn stable_version(version: &str) -> Option<[u32; 3]> {
    if !version
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b'.')
    {
        return None;
    }
    let mut parts = version.split('.').map(|part| {
        if part.len() > 1 && part.starts_with('0') {
            None
        } else {
            part.parse().ok()
        }
    });
    let parsed: [u32; 3] = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(parsed)
}

async fn fetch_catalog_client_version(client: &reqwest::Client, endpoint: &str) -> Result<String> {
    let response = client
        .get(endpoint)
        .timeout(Duration::from_secs(3))
        .send()
        .await?
        .error_for_status()?;
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        ensure!(
            bytes.len().saturating_add(chunk.len()) <= 64 * 1024,
            "Codex release metadata exceeds size limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    let metadata: Value = serde_json::from_slice(&bytes)?;
    ensure!(
        metadata["name"] == "@openai/codex",
        "unexpected Codex release package"
    );
    let version = metadata["version"]
        .as_str()
        .context("Codex release omitted version")?;
    ensure!(
        stable_version(version).is_some(),
        "Codex release is not a stable numeric version"
    );
    Ok(version.to_owned())
}

impl SubscriptionAccess {
    fn is_api_key(&self) -> bool {
        self.account_id.is_empty()
    }

    fn endpoint(&self) -> &'static str {
        if self.is_api_key() {
            API_ENDPOINT
        } else {
            ENDPOINT
        }
    }

    async fn send_with_recovery(
        &mut self,
        request: reqwest::RequestBuilder,
        expected_account: &str,
        refresh: impl std::future::Future<Output = Result<Self>>,
    ) -> Result<reqwest::Response> {
        ensure!(
            self.identity() == expected_account,
            "OpenAI credentials changed during this turn; retry to use the currently selected account"
        );
        if self.is_api_key() {
            return request
                .bearer_auth(&self.token)
                .send()
                .await
                .context("OpenAI API connection failed");
        }
        let retry = request
            .try_clone()
            .context("Codex request cannot be replayed for authentication recovery")?;
        let response = request
            .bearer_auth(&self.token)
            .header("ChatGPT-Account-Id", &self.account_id)
            .send()
            .await
            .context("Codex subscription connection failed")?;
        if response.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        drop(response);
        let refreshed = refresh.await?;
        ensure!(
            refreshed.identity() == expected_account,
            "OpenAI account changed during authentication recovery; retry to use the currently selected account"
        );
        *self = refreshed;
        retry
            .bearer_auth(&self.token)
            .header("ChatGPT-Account-Id", &self.account_id)
            .send()
            .await
            .context("Codex subscription connection failed")
    }

    fn identity(&self) -> String {
        if self.is_api_key() {
            return format!(
                "api-sha256:{}",
                hex::encode(Sha256::digest(format!("borg:openai:api:{}", self.token)))
            );
        }
        format!(
            "sha256:{}",
            hex::encode(Sha256::digest(format!(
                "borg:codex:account:{}",
                self.account_id
            )))
        )
    }

    async fn model_capabilities(
        &mut self,
        client: &reqwest::Client,
        model: &str,
    ) -> Result<ModelCapabilities> {
        let account = self.identity();
        if let Some(entry) = MODELS.lock().await.as_mut()
            && entry.account == account
            && let Some(found) = entry.models.iter().find(|entry| entry.slug == model)
        {
            // Serve this account's last catalog and revalidate it off the
            // request path rather than delaying the first token.
            if entry.fetched.elapsed() >= CATALOG_CACHE_TTL {
                entry.fetched = Instant::now();
                let (mut access, client) = (self.clone(), client.clone());
                tokio::spawn(async move {
                    if let Err(error) = access.fetch_catalog(&client).await {
                        tracing::warn!(%error, "Codex model catalog revalidation failed");
                    }
                });
            }
            return Ok(found.clone());
        }
        self.fetch_catalog_with_version_mode(client, false).await?;
        if let Some(found) = MODELS
            .lock()
            .await
            .as_ref()
            .and_then(|entry| entry.models.iter().find(|entry| entry.slug == model))
            .cloned()
        {
            return Ok(found);
        }
        // Only pay the external npmjs version lookup if the requested model was
        // missing from the catalog fetched with the bundled fallback version.
        self.fetch_catalog_with_version_mode(client, true).await?;
        MODELS
            .lock()
            .await
            .as_ref()
            .and_then(|entry| entry.models.iter().find(|entry| entry.slug == model))
            .cloned()
            .context("selected model is not available in this Codex account's catalog")
    }

    async fn fetch_catalog(&mut self, client: &reqwest::Client) -> Result<()> {
        self.fetch_catalog_with_version_mode(client, false).await
    }

    async fn fetch_catalog_with_version_mode(
        &mut self,
        client: &reqwest::Client,
        blocking_version: bool,
    ) -> Result<()> {
        let version = catalog_client_version(client, blocking_version).await;
        let account = self.identity();
        // The catalog gates model visibility on its client protocol version, not Borg releases.
        // Keep Borg identified by originator; no installed executable is needed.
        let rejected_token = self.token.clone();
        let auth_file = self.auth_file.clone();
        let response = self
            .send_with_recovery(
                client
                    .get(MODELS_ENDPOINT)
                    .query(&[("client_version", version.as_str())])
                    .header("originator", "borg")
                    .timeout(Duration::from_secs(30)),
                &account,
                Self::read_with(auth_file, Some(rejected_token)),
            )
            .await?;
        let response = check_subscription_response(response).await?;
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("Codex model catalog disconnected")?;
            ensure!(
                bytes.len().saturating_add(chunk.len()) <= MAX_EVENT_BYTES,
                "Codex model catalog exceeds size limit"
            );
            bytes.extend_from_slice(&chunk);
        }
        #[derive(Deserialize)]
        struct Catalog {
            models: Vec<ModelCapabilities>,
        }
        let catalog: Catalog =
            serde_json::from_slice(&bytes).context("invalid Codex model catalog")?;
        *MODELS.lock().await = Some(CachedModels {
            account,
            fetched: Instant::now(),
            models: catalog.models,
        });
        Ok(())
    }

    async fn read_with(
        auth_file: Option<std::path::PathBuf>,
        rejected_token: Option<String>,
    ) -> Result<Self> {
        use crate::credentials::{openai_api_key, openai_auth_mode, openai_uses_api_key};
        openai_auth_mode()?;
        if openai_uses_api_key() {
            return Ok(Self {
                token: openai_api_key()
                    .context("OpenAI API key missing; add one with borg login codex --api-key")?,
                account_id: String::new(),
                auth_file,
            });
        }
        let access =
            crate::openai_subscription::access_from(auth_file.clone(), rejected_token).await?;
        Ok(Self {
            token: access.token,
            account_id: access.account_id,
            auth_file,
        })
    }
}

// The public API does not return context-window metadata in Responses usage.
// Use its own catalog, never the subscription catalog's smaller default window.
// Exact documented IDs cover newly released models before models.dev catches up:
// https://developers.openai.com/api/docs/models/gpt-6.1-sol (1.05M context,
// 128K maximum OUTPUT). Unknown models remain unknown, not guessed by prefix.
fn api_context_window(model: &str) -> Option<u64> {
    crate::models_catalog::context_window("openai", model)
        .filter(|window| *window > 0)
        .or(match model {
            "gpt-6.2-astra" | "gpt-6.2-sol" | "gpt-6.1-sol" | "gpt-6.1-terra" | "gpt-6-sol"
            | "gpt-6-astra" => Some(1_050_000),
            _ => None,
        })
}

impl CodexModelProvider {
    /// Non-secret access identity, captured by Borg for this turn only.
    pub async fn account_identity() -> Result<String> {
        Ok(SubscriptionAccess::read_with(None, None).await?.identity())
    }

    /// Non-secret access identity for a controller-restored per-session auth
    /// file, so a managed session records the identity of the subscription it
    /// actually used rather than the host-local one.
    pub async fn account_identity_from(auth_file: Option<std::path::PathBuf>) -> Result<String> {
        Ok(SubscriptionAccess::read_with(auth_file, None)
            .await?
            .identity())
    }

    pub async fn context_window_for_account_with_auth(
        &self,
        expected_account: &str,
        auth_file: Option<std::path::PathBuf>,
    ) -> Result<Option<u64>> {
        let mut access = SubscriptionAccess::read_with(auth_file, None).await?;
        ensure!(
            access.identity() == expected_account,
            "OpenAI credentials changed during this turn; retry to use the currently selected account"
        );
        if access.is_api_key() {
            return Ok(api_context_window(&self.model));
        }
        let capabilities = access
            .model_capabilities(&model_http_client(expected_account)?, &self.model)
            .await?;
        Ok(Some(capabilities.usable_context_window()?))
    }

    /// The `(fast, ultrafast)` tiers this model offers on the given
    /// credential, from the account's catalog. The API-key route has no
    /// catalog, so its tiers cannot be confirmed.
    pub async fn speed_tiers_with_auth(
        &self,
        auth_file: Option<std::path::PathBuf>,
    ) -> Result<(bool, bool)> {
        let mut access = SubscriptionAccess::read_with(auth_file, None).await?;
        ensure!(
            !access.is_api_key(),
            "an OpenAI API key has no model catalog to confirm speed tiers"
        );
        let account = access.identity();
        let capabilities = access
            .model_capabilities(&model_http_client(&account)?, &self.model)
            .await?;
        Ok((
            capabilities.supports_fast(),
            capabilities.supports_ultrafast(),
        ))
    }

    /// Keep the credentials selected at turn admission stable while this turn runs.
    pub async fn model_turn_for_account(
        &self,
        request: ModelTurnRequest,
        progress: Option<UnboundedSender<ProviderProgress>>,
        expected_account: &str,
    ) -> std::result::Result<ModelTurnResult, ProviderCallError> {
        self.model_turn_for_account_with_auth(request, progress, expected_account, None)
            .await
    }

    /// As `model_turn_for_account`, but read ChatGPT credentials from an
    /// explicit per-session auth file restored by the controller.
    pub async fn model_turn_for_account_with_auth(
        &self,
        request: ModelTurnRequest,
        progress: Option<UnboundedSender<ProviderProgress>>,
        expected_account: &str,
        auth_file: Option<std::path::PathBuf>,
    ) -> std::result::Result<ModelTurnResult, ProviderCallError> {
        self.model_turn_capped(request, progress, expected_account, None, auth_file, false)
            .await
    }

    /// Native Codex V2 compaction over the selected subscription's Responses transport.
    pub async fn compact_for_account_with_auth(
        &self,
        mut request: ModelTurnRequest,
        progress: Option<UnboundedSender<ProviderProgress>>,
        expected_account: &str,
        auth_file: Option<std::path::PathBuf>,
    ) -> std::result::Result<ModelCompactionResult, ProviderCallError> {
        // Decide from the admitted identity, not from the mere presence of an API key.
        if !expected_account.starts_with("sha256:") {
            return Ok(ModelCompactionResult::Unsupported {
                reason: "native compaction is enabled only for Codex subscriptions".into(),
            });
        }
        request.output_schema = None;
        self.model_turn_capped(request, progress, expected_account, None, auth_file, true)
            .await
            .map(|result| ModelCompactionResult::Compacted(Box::new(result)))
    }

    /// Re-send `request` with a minimal output budget so OpenAI resets the
    /// expiry on the prompt cache entry this account already holds.
    ///
    /// The refresh goes to the same endpoint under the same account identity,
    /// carrying the same `prompt_cache_key`, because a refresh sent on any
    /// other route would warm a cache the next real turn never reads. Only the
    /// usage is returned: the assistant message, its reasoning and any tool
    /// calls it produced are dropped without ever reaching the conversation.
    pub async fn refresh_prompt_cache_for_account(
        &self,
        request: ModelTurnRequest,
        expected_account: &str,
        refresh: PromptCacheRefresh,
    ) -> std::result::Result<ProviderCallUsage, ProviderCallError> {
        self.refresh_prompt_cache_for_account_with_auth(request, expected_account, refresh, None)
            .await
    }

    pub async fn refresh_prompt_cache_for_account_with_auth(
        &self,
        request: ModelTurnRequest,
        expected_account: &str,
        refresh: PromptCacheRefresh,
        auth_file: Option<std::path::PathBuf>,
    ) -> std::result::Result<ProviderCallUsage, ProviderCallError> {
        self.model_turn_capped(
            request,
            None,
            expected_account,
            Some(refresh),
            auth_file,
            false,
        )
        .await
        .map(|result| result.usage)
    }

    async fn model_turn_capped(
        &self,
        mut request: ModelTurnRequest,
        progress: Option<UnboundedSender<ProviderProgress>>,
        expected_account: &str,
        refresh: Option<PromptCacheRefresh>,
        auth_file: Option<std::path::PathBuf>,
        compact: bool,
    ) -> std::result::Result<ModelTurnResult, ProviderCallError> {
        request
            .request_id
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
        // See the same guard in `openai_compatible`: a refresh gets its own
        // client request id so an upstream cannot deduplicate it against the
        // real turn and return without refreshing anything.
        if compact && let Some(id) = request.request_id.as_mut() {
            id.push_str(":compact");
        }
        if refresh.is_some()
            && let Some(id) = request.request_id.as_mut()
        {
            id.push_str(":warm");
        }
        let started = Instant::now();
        let mut trace = ProviderAttemptTrace {
            invocation: ProviderInvocation {
                provider_label: "codex-model".into(),
                executable: ENDPOINT.into(),
                args: Vec::new(),
                cwd: None,
                model: Some(self.model.clone()),
                effort: Some(self.effort.clone()),
            },
            exit_status: None,
            stdout: String::new(),
            stderr: String::new(),
        };
        let result = async {
            let mut access = SubscriptionAccess::read_with(auth_file, None).await?;
            trace.invocation.executable = access.endpoint().into();
            ensure!(access.identity() == expected_account,
                "OpenAI credentials changed during this turn; retry to use the currently selected account");
            ensure!(!compact || !access.is_api_key(), "native compaction requires the selected Codex subscription");
            let client = model_http_client(expected_account)?;
            let capabilities = if access.is_api_key() {
                None
            } else {
                let capabilities = access.model_capabilities(&client, &self.model).await?;
                ensure!(capabilities.supported_reasoning_levels.iter().any(|level| level.effort == self.effort),
                    "selected effort is not supported by this Codex model");
                ensure!(!request.fast || capabilities.supports_fast(),
                    "fast mode is not supported by this Codex model");
                ensure!(!request.ultrafast || capabilities.supports_ultrafast(),
                    "ultrafast mode is not supported by this Codex model or account");
                Some(capabilities)
            };
            let context_window = match capabilities.as_ref() {
                Some(capabilities) => Some(capabilities.usable_context_window()?),
                None => api_context_window(&self.model),
            };
            // Read the protocol shape from the credential actually in use.
            // A catalogue cached by an earlier subscription login describes
            // what that front end accepts, not what the public API accepts.
            let mut body = self.request_body_for_account(
                &mut request,
                expected_account,
                capabilities.as_ref(),
                !access.is_api_key(),
            )?;
            // Reasoning tokens count against `max_output_tokens` on the
            // Responses API, so this cap bounds the whole refresh, not just
            // its visible text.
            if let Some(refresh) = refresh {
                body["max_output_tokens"] = json!(refresh.max_output_tokens);
            }
            if compact {
                body["input"].as_array_mut().context("Codex input is not an array")?
                    .push(json!({"type": "compaction_trigger"}));
            }
            let endpoint = access.endpoint();
            publish_model_audit(progress.as_ref(), "native_model_request", json!({
                "request_id": request.request_id,
                "session_id": request.session_id,
                "protocol": "openai_responses", "native_compaction": compact,
                "model": self.model, "effort": self.effort, "fast": request.fast, "ultrafast": request.ultrafast,
                "reasoning": body["reasoning"], "text": body.get("text"),
                "stream_options": body.get("stream_options"),
                "responses_lite": capabilities.as_ref().is_some_and(|c| c.use_responses_lite),
                "supports_reasoning_effort_updates": capabilities.as_ref().is_some_and(|c| c.supports_reasoning_effort_updates),
                "configuration_update_count": body["input"].as_array().map(|input| input.iter().filter(|item| item["type"] == "configuration_update").count()),
                "raw_context_window_tokens": capabilities.as_ref().and_then(|c| c.context_window.or(c.max_context_window)).or(context_window),
                "max_context_window_tokens": capabilities.as_ref().and_then(|c| c.max_context_window),
                "effective_context_window_tokens": context_window,
                "effective_context_window_percent": capabilities.as_ref().map(|c| c.effective_context_window_percent),
                "prompt_cache_key": request.prompt_cache_key,
                "instructions_sha256": hex::encode(Sha256::digest(request.messages.iter().filter_map(|message| match message {
                    ModelMessage::System { content } => Some(content.as_str()), _ => None,
                }).collect::<Vec<_>>().join("\n\n").as_bytes())),
                "tools_sha256": hex::encode(Sha256::digest(serde_json::to_vec(&request.tools)?)),
                "auth": if access.is_api_key() { "api_key" } else { "subscription_oauth" },
                "input_items": body["input"].as_array().map(Vec::len),
                "image_base64_bytes": request.messages.iter().map(|message| match message {
                    ModelMessage::User { attachments, .. } | ModelMessage::Tool { attachments, .. } =>
                        attachments.iter().map(|image| image.data_base64.len()).sum::<usize>(),
                    _ => 0,
                }).sum::<usize>(),
                "agent_loop": "borg",
            }));
            let (mut message, response) = self
                .send_with_terminal_retries(&client, &mut access, expected_account,
                    &request, (endpoint, &body), progress.as_ref()).await?;
            if compact {
                let output = response["output"].as_array().context("Codex compaction output is missing")?;
                ensure!(response["status"] == "completed"
                    && output.iter().filter(|item| item["type"] == "compaction").count() == 1,
                    "Codex native compaction must complete with exactly one compaction item");
                if let ModelMessage::Assistant { content, reasoning_content, tool_calls,
                    provider_state: Some(ModelProviderState::OpenAiResponses { output, .. }), .. } = &mut message {
                    output.retain(|item| item["type"] == "compaction");
                    *content = None;
                    *reasoning_content = None;
                    tool_calls.clear();
                }
            }
            if let ModelMessage::Assistant { provider_state: Some(ModelProviderState::OpenAiResponses { account_identity, request_model, request_effort, effective_effort, .. }), .. } = &mut message {
                *account_identity = Some(expected_account.to_string());
                *request_model = Some(self.model.clone());
                *request_effort = body["reasoning"]["effort"].as_str().map(str::to_owned);
                *effective_effort = Some(self.wire_effort().to_owned());
            }
            Ok::<_, anyhow::Error>((message, response, context_window, access.is_api_key()))
        }
        .await;
        match result {
            Ok((message, raw_response, context_window, api_key)) => {
                trace.exit_status = Some(0);
                let has_tools = matches!(&message, ModelMessage::Assistant { tool_calls, .. } if !tool_calls.is_empty());
                let finish_reason = if response_hit_output_limit(&raw_response)
                    || response_completed_without_answer(&raw_response)
                {
                    "length"
                } else if has_tools {
                    "tool_calls"
                } else {
                    "stop"
                };
                Ok(ModelTurnResult {
                    message,
                    finish_reason: finish_reason.into(),
                    usage: ProviderCallUsage {
                        duration_ms: crate::runtime::elapsed_millis_u64(started),
                        context_window_tokens: context_window,
                        cost_basis: if api_key {
                            CostBasis::Unavailable
                        } else {
                            CostBasis::SubscriptionEquivalent
                        },
                        ..response_usage(&raw_response)
                    },
                    raw_response,
                    trace,
                })
            }
            Err(error) => {
                let message = if trace.invocation.executable == API_ENDPOINT {
                    error
                        .to_string()
                        .replace("Codex subscription", "OpenAI API")
                } else {
                    error.to_string()
                };
                trace.exit_status = Some(1);
                trace.stderr = message.clone();
                Err(ProviderCallError {
                    message,
                    trace: Box::new(trace),
                    session_id: None,
                    // The subscription call fails through anyhow, so the
                    // transport cause is still reachable in its chain.
                    kind: crate::provider::classify_provider_error(&error),
                })
            }
        }
    }

    fn request_body_for_account(
        &self,
        request: &mut ModelTurnRequest,
        expected_account: &str,
        capabilities: Option<&ModelCapabilities>,
        subscription_only: bool,
    ) -> Result<Value> {
        ensure!(
            !request.fast || subscription_only,
            "fast mode requires subscription admission; API-key billing is not allowed"
        );
        for message in &mut request.messages {
            if let ModelMessage::Assistant { provider_state, .. } = message
                && let Some(ModelProviderState::OpenAiResponses {
                    account_identity, ..
                }) = provider_state
                && account_identity.as_deref() != Some(expected_account)
            {
                *provider_state = None;
            }
        }
        self.request_body_with_capabilities(request, capabilities, subscription_only)
    }

    /// Execute one Responses-API turn against an arbitrary Bearer-authenticated
    /// gateway (such as OpenCode Go models whose catalog declares
    /// `recommended_api == "responses"`).
    pub async fn model_turn_via_gateway(
        &self,
        mut request: ModelTurnRequest,
        progress: Option<UnboundedSender<ProviderProgress>>,
        gateway: &ModelGateway,
    ) -> std::result::Result<ModelTurnResult, ProviderCallError> {
        request
            .request_id
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
        let label = gateway
            .label
            .clone()
            .unwrap_or_else(|| "openai-responses".to_string());
        let started = Instant::now();
        let mut trace = ProviderAttemptTrace {
            invocation: ProviderInvocation {
                provider_label: label.clone(),
                executable: gateway.endpoint.clone(),
                args: Vec::new(),
                cwd: None,
                model: Some(self.model.clone()),
                effort: (!self.effort.trim().is_empty()).then(|| self.effort.clone()),
            },
            exit_status: None,
            stdout: String::new(),
            stderr: String::new(),
        };
        let account_identity = format!("gateway:{label}");
        let body = match self.gateway_request_body(&mut request, &account_identity) {
            Ok(body) => body,
            Err(error) => {
                let message = error.to_string();
                trace.exit_status = Some(1);
                trace.stderr = message.clone();
                return Err(ProviderCallError {
                    message,
                    trace: Box::new(trace),
                    session_id: None,
                    kind: super::ProviderErrorKind::Unknown,
                });
            }
        };
        publish_model_audit(
            progress.as_ref(),
            "native_model_request",
            json!({
                "request_id": request.request_id,
                "session_id": request.session_id,
                "protocol": "openai_responses",
                "gateway": label,
                "model": self.model,
                "effort": (!self.effort.trim().is_empty()).then_some(self.effort.as_str()),
                "reasoning": body.get("reasoning"),
            }),
        );
        let client = match model_http_client(&account_identity) {
            Ok(client) => client,
            Err(error) => {
                let message = error.to_string();
                trace.exit_status = Some(1);
                trace.stderr = message.clone();
                return Err(ProviderCallError {
                    message,
                    trace: Box::new(trace),
                    session_id: None,
                    kind: super::ProviderErrorKind::Unknown,
                });
            }
        };
        let mut http = client
            .post(&gateway.endpoint)
            .header("Accept", "text/event-stream")
            .json(&body);
        if !gateway.bearer_token.trim().is_empty() {
            http = http.bearer_auth(gateway.bearer_token.trim());
        }
        for (name, value) in &gateway.headers {
            http = http.header(name, value);
        }
        if let Some(id) = &request.request_id {
            http = http.header("X-Client-Request-Id", id);
        }
        let send_started = Instant::now();
        let response = match apply_provider_request_timeout(http).send().await {
            Ok(response) => response,
            Err(error) => {
                let err = anyhow::Error::new(error.without_url());
                let message = format!("{label} request failed: {err:#}");
                trace.exit_status = Some(1);
                trace.stderr = message.clone();
                return Err(ProviderCallError {
                    message,
                    trace: Box::new(trace),
                    session_id: None,
                    kind: crate::provider::classify_provider_error(&err),
                });
            }
        };
        let status = response.status();
        publish_model_audit(
            progress.as_ref(),
            "native_model_transport",
            json!({
                "request_id": request.request_id,
                "attempt": 1,
                "phase": "response_headers",
                "send_ms": crate::runtime::elapsed_millis_u64(send_started),
                "status": status.as_u16(),
            }),
        );
        if !status.is_success() {
            let raw_text = read_provider_error_response_text(response)
                .await
                .unwrap_or_else(|error| error.to_string());
            let message = format!("{label} request failed with HTTP {status}: {raw_text}");
            trace.exit_status = Some(1);
            trace.stderr = message.clone();
            return Err(ProviderCallError {
                message,
                trace: Box::new(trace),
                session_id: None,
                kind: super::openai_compatible::compatible_provider_error_kind(
                    &raw_text,
                    status.as_u16(),
                ),
            });
        }
        match self
            .read_stream(response, progress.as_ref(), request.request_id.as_deref())
            .await
        {
            Ok((mut message, raw_response)) => {
                if let ModelMessage::Assistant {
                    provider_state:
                        Some(ModelProviderState::OpenAiResponses {
                            account_identity: state_account,
                            request_model,
                            request_effort,
                            effective_effort,
                            ..
                        }),
                    ..
                } = &mut message
                {
                    *state_account = Some(account_identity);
                    *request_model = Some(self.model.clone());
                    *request_effort = body
                        .get("reasoning")
                        .and_then(|r| r.get("effort"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    *effective_effort =
                        (!self.effort.trim().is_empty()).then(|| self.wire_effort().to_owned());
                }
                trace.exit_status = Some(0);
                let has_tools = matches!(
                    &message,
                    ModelMessage::Assistant { tool_calls, .. } if !tool_calls.is_empty()
                );
                let finish_reason = if response_hit_output_limit(&raw_response)
                    || response_completed_without_answer(&raw_response)
                {
                    "length"
                } else if has_tools {
                    "tool_calls"
                } else {
                    "stop"
                };
                Ok(ModelTurnResult {
                    message,
                    finish_reason: finish_reason.into(),
                    usage: ProviderCallUsage {
                        duration_ms: crate::runtime::elapsed_millis_u64(started),
                        context_window_tokens: gateway.context_window_tokens,
                        cost_basis: if gateway.label.as_deref()
                            == Some(super::opencode_model::LABEL)
                        {
                            CostBasis::SubscriptionEquivalent
                        } else {
                            CostBasis::Unavailable
                        },
                        ..response_usage(&raw_response)
                    },
                    raw_response,
                    trace,
                })
            }
            Err(error) => {
                let message = error.to_string();
                trace.exit_status = Some(1);
                trace.stderr = message.clone();
                Err(ProviderCallError {
                    message,
                    trace: Box::new(trace),
                    session_id: None,
                    kind: crate::provider::classify_provider_error(&error),
                })
            }
        }
    }

    fn gateway_request_body(
        &self,
        request: &mut ModelTurnRequest,
        account_identity: &str,
    ) -> Result<Value> {
        let mut body = self.request_body_for_account(request, account_identity, None, false)?;
        let effort = self.effort.trim();
        if (effort.is_empty() || effort.eq_ignore_ascii_case("none"))
            && let Some(obj) = body.as_object_mut()
        {
            obj.remove("reasoning");
        }
        Ok(body)
    }

    #[cfg(test)]
    fn request_body(&self, request: &ModelTurnRequest) -> Result<Value> {
        self.request_body_with_capabilities(request, None, false)
    }

    fn wire_effort(&self) -> &str {
        if self.effort == "ultra" {
            "max"
        } else {
            &self.effort
        }
    }

    /// `subscription_only` is true when the request will be authenticated by a
    /// ChatGPT subscription rather than a plain API key.
    ///
    /// The two are not the same protocol. The subscription front end accepts
    /// extra input item types -- `configuration_update` to move reasoning
    /// effort mid-conversation, and the `additional_tools` / developer-message
    /// prefix -- that the public Responses API rejects outright. A cached
    /// model catalogue left behind by an earlier subscription login would
    /// otherwise keep enabling them on the API-key path, and the provider
    /// answers `invalid_value` on `input`, with nothing to act on. The flag is
    /// read from the credential actually in use, not from the catalogue.
    fn request_body_with_capabilities(
        &self,
        request: &ModelTurnRequest,
        capabilities: Option<&ModelCapabilities>,
        subscription_only: bool,
    ) -> Result<Value> {
        ensure!(
            !(request.fast && request.ultrafast),
            "choose either fast or ultrafast mode"
        );
        let mut input = Vec::new();
        let mut instructions = Vec::new();
        let effort_updates =
            subscription_only && capabilities.is_some_and(|c| c.supports_reasoning_effort_updates);
        let baseline = if effort_updates {
            request
                .messages
                .iter()
                .find_map(|message| match message {
                    ModelMessage::Assistant {
                        provider_state:
                            Some(ModelProviderState::OpenAiResponses {
                                request_model: Some(model),
                                request_effort: Some(effort),
                                ..
                            }),
                        ..
                    } if model == &self.model => Some(effort.as_str()),
                    _ => None,
                })
                .unwrap_or(self.wire_effort())
        } else {
            self.wire_effort()
        };
        // The top-level reasoning field already applies the baseline.
        let mut applied_effort = Some(baseline);
        for message in &request.messages {
            match message {
                ModelMessage::System { content } => instructions.push(content.as_str()),
                ModelMessage::User {
                    content,
                    attachments,
                } => {
                    let mut blocks = vec![json!({"type": "input_text", "text": content})];
                    for attachment in attachments {
                        ensure!(
                            attachment.media_type.starts_with("image/"),
                            "Codex model attachment must be an image"
                        );
                        let (media_type, data) = crate::image_tiles::fit(
                            &attachment.media_type,
                            &attachment.data_base64,
                            u32::MAX,
                        );
                        if !image_decodes(&data) {
                            blocks.push(json!({"type": "input_text", "text":
                                "An attached image could not be decoded. Please provide a valid image file."}));
                            continue;
                        }
                        blocks.push(
                            json!({"type": "input_image", "image_url": format!("data:{media_type};base64,{data}")}),
                        );
                    }
                    input.push(json!({"role": "user", "content": blocks}));
                }
                ModelMessage::Assistant {
                    provider_state:
                        Some(ModelProviderState::OpenAiResponses {
                            output,
                            request_model,
                            effective_effort,
                            ..
                        }),
                    tool_calls,
                    ..
                } => {
                    let output_start = input.len();
                    // Configuration is authored from Borg's durable request
                    // metadata, never from an assistant's output items.
                    input.extend(
                        output
                            .iter()
                            .filter(|item| item["type"] != "configuration_update")
                            // Request repair removes unanswered portable calls;
                            // native replay must not put them back on the wire.
                            .filter(|item| {
                                item["type"] != "function_call"
                                    || item["call_id"].as_str().is_some_and(|id| {
                                        tool_calls.iter().any(|call| call.id == id)
                                    })
                            })
                            .cloned(),
                    );
                    if effort_updates
                        && request_model.as_deref() == Some(&self.model)
                        && let Some(effort) = effective_effort.as_deref()
                        && Some(effort) != applied_effort
                    {
                        // Compaction supersedes earlier configuration. Apply a
                        // required effort transition after it, not before it.
                        let update_index = if output.iter().any(|item| item["type"] == "compaction")
                        {
                            input.len()
                        } else {
                            output_start
                        };
                        input.insert(
                            update_index,
                            json!({"type":"configuration_update","reasoning":{"effort":effort}}),
                        );
                        applied_effort = Some(effort);
                    }
                }
                ModelMessage::Assistant {
                    content,
                    tool_calls,
                    ..
                } => {
                    if let Some(content) = content {
                        input.push(json!({"role": "assistant", "content": [{"type": "output_text", "text": content}]}));
                    }
                    for call in tool_calls {
                        ensure!(
                            call.kind == "function",
                            "unsupported Codex model history tool type"
                        );
                        input.push(json!({"type": "function_call", "call_id": call.id,
                            "name": call.function.name, "arguments": call.function.arguments}));
                    }
                }
                ModelMessage::Tool {
                    tool_call_id,
                    content,
                    attachments,
                } => {
                    let (output, images) =
                        function_call_output(tool_call_id, content, attachments)?;
                    input.push(output);
                    if let Some(blocks) = images {
                        input.push(json!({"role": "user", "content": blocks}));
                    }
                }
            }
        }
        if effort_updates && applied_effort != Some(self.wire_effort()) {
            input.push(
                json!({"type":"configuration_update","reasoning":{"effort":self.wire_effort()}}),
            );
        }
        let tools: Vec<_> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function", "name": tool.name, "description": tool.description,
                    "parameters": tool.input_schema, "strict": false
                })
            })
            .collect();
        let instructions = instructions.join("\n\n");
        if subscription_only && capabilities.is_some_and(|c| c.use_responses_lite) {
            let namespace = uuid::Uuid::new_v5(
                &uuid::Uuid::NAMESPACE_OID,
                request
                    .prompt_cache_key
                    .as_deref()
                    .or(request.session_id.as_deref())
                    .unwrap_or("borg-unscoped")
                    .as_bytes(),
            );
            let mut prefix = vec![
                json!({"type":"additional_tools", "role":"developer", "tools":tools,
                "id":format!("at_{}",uuid::Uuid::new_v5(&namespace,&serde_json::to_vec(&tools)?))}),
            ];
            if !instructions.is_empty() {
                prefix.push(json!({"type":"message", "role":"developer",
                    "id":format!("msg_{}",uuid::Uuid::new_v5(&namespace,instructions.as_bytes())),
                    "content":[{"type":"input_text","text":instructions}]}));
            }
            input.splice(0..0, prefix);
        }
        let mut body = json!({"model": self.model, "instructions": instructions,
            "input": input, "tools": tools, "tool_choice": "auto", "parallel_tool_calls": true,
            "reasoning": {"effort": baseline, "summary": "detailed"},
            "store": false, "stream": true, "include": ["reasoning.encrypted_content"]});
        if let Some(capabilities) = capabilities {
            if capabilities.use_responses_lite {
                body["instructions"] = json!("");
                body.as_object_mut().unwrap().remove("tools");
                body["reasoning"]["context"] = json!("all_turns");
                body["parallel_tool_calls"] = json!(false);
            }
            if !capabilities.supports_reasoning_summary_parameter {
                body["reasoning"].as_object_mut().unwrap().remove("summary");
            }
            if capabilities.support_verbosity
                && let Some(verbosity) = &capabilities.default_verbosity
            {
                body["text"] = json!({"verbosity":verbosity});
            }
        }
        if request.ultrafast {
            body["service_tier"] = json!("ultrafast");
        } else if request.fast {
            body["service_tier"] = json!("priority");
        }
        if let Some(key) = &request.prompt_cache_key {
            body["prompt_cache_key"] = json!(key);
        }
        if let Some(schema) = &request.output_schema {
            if body.get("text").is_none() {
                body["text"] = json!({});
            }
            body["text"]["format"] = json!({"type": "json_schema", "name": "borg_response", "strict": true, "schema": schema});
        }
        Ok(body)
    }

    async fn send(
        &self,
        client: &reqwest::Client,
        endpoint: &str,
        access: &mut SubscriptionAccess,
        expected_account: &str,
        request: &ModelTurnRequest,
        body: &Value,
    ) -> Result<reqwest::Response> {
        let routing_hint = if request.ultrafast {
            format!("model={};tier=ultrafast", self.model)
        } else if request.fast {
            format!("model={};tier=priority", self.model)
        } else {
            format!("model={}", self.model)
        };
        let mut http = client
            .post(endpoint)
            .header("originator", "borg")
            .header("x-codex-routing-hint", routing_hint)
            .header("Accept", "text/event-stream")
            .json(body);
        // ChatGPT derives Responses cache affinity from `session-id`, and the
        // upstream client sets that header to the prompt cache key rather than
        // to the session's own identity (openai/codex#44862, and
        // `build_session_headers` in codex-rs). Sending a different spelling
        // routes the turn by something the backend does not key on, so the
        // prefix a previous turn cached is not necessarily the one this turn is
        // matched against. The session's real identity still travels below.
        if let Some(affinity) = request
            .prompt_cache_key
            .as_ref()
            .or(request.session_id.as_ref())
        {
            http = http.header("session-id", affinity);
        }
        if let Some(id) = &request.session_id {
            http = http.header("thread-id", id);
        }
        if !access.is_api_key() && body["reasoning"]["context"] == "all_turns" {
            http = http.header("x-openai-internal-codex-responses-lite", "true");
        }
        // Sticky routing for the rest of the turn: without it every request
        // looks like a new turn to the backend and is routed afresh.
        if let Some(token) = request.turn_routing.get() {
            http = http.header(TURN_STATE_HEADER, token);
        }
        if let Some(id) = &request.request_id {
            http = http.header("X-Client-Request-Id", id);
        }
        let rejected_token = access.token.clone();
        let auth_file = access.auth_file.clone();
        let response = access
            .send_with_recovery(
                apply_provider_request_timeout(http),
                expected_account,
                SubscriptionAccess::read_with(auth_file, Some(rejected_token)),
            )
            .await?;
        if response.status().is_success()
            && let Some(token) = response
                .headers()
                .get(TURN_STATE_HEADER)
                .and_then(|value| value.to_str().ok())
        {
            request.turn_routing.record(token);
        }
        Ok(response)
    }

    async fn send_with_terminal_retries(
        &self,
        client: &reqwest::Client,
        access: &mut SubscriptionAccess,
        expected_account: &str,
        request: &ModelTurnRequest,
        wire: (&str, &Value),
        progress: Option<&UnboundedSender<ProviderProgress>>,
    ) -> Result<(ModelMessage, Value)> {
        for attempt in 1..=3 {
            let started = Instant::now();
            let response = self
                .send(client, wire.0, access, expected_account, request, wire.1)
                .await;
            publish_model_audit(
                progress,
                "native_model_transport",
                json!({
                    "request_id": request.request_id, "attempt": attempt,
                    "phase": if response.is_ok() { "response_headers" } else { "request_failed" },
                    "send_ms": crate::runtime::elapsed_millis_u64(started),
                    "status": response.as_ref().ok().map(|response| response.status().as_u16()),
                }),
            );
            let response = response?;
            // Each read owns a fresh ResponseState. Nothing from an unsuccessful
            // attempt becomes a returned message or an executable tool call.
            match self
                .read_stream(response, progress, request.request_id.as_deref())
                .await
            {
                Ok(result) => return Ok(result),
                Err(error) => {
                    let retryable = error
                        .downcast_ref::<TerminalResponseFailure>()
                        .is_some_and(|failure| failure.retryable);
                    publish_model_audit(
                        progress,
                        "native_model_attempt_failed",
                        json!({
                            "request_id": request.request_id, "attempt": attempt,
                            "retryable": retryable, "will_retry": retryable && attempt < 3,
                        }),
                    );
                    if !retryable || attempt == 3 {
                        return Err(error);
                    }
                    tokio::time::sleep(Duration::from_millis(250 * attempt)).await;
                }
            }
        }
        unreachable!()
    }

    async fn read_stream(
        &self,
        response: reqwest::Response,
        progress: Option<&UnboundedSender<ProviderProgress>>,
        request_id: Option<&str>,
    ) -> Result<(ModelMessage, Value)> {
        let started = Instant::now();
        let mut first_chunk = true;
        let mut first_event = true;
        let response = check_subscription_response(response).await?;
        let mut stream = response.bytes_stream();
        let mut buffer = Vec::new();
        let mut data = String::new();
        let mut total = 0usize;
        let mut state = ResponseState::default();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                let error = anyhow::Error::new(error.without_url());
                let message = format!("Codex model stream disconnected: {error:#}");
                error.context(message)
            })?;
            if first_chunk && !chunk.is_empty() {
                first_chunk = false;
                publish_model_audit(
                    progress,
                    "native_model_transport",
                    json!({
                        "request_id": request_id, "phase": "first_body_chunk",
                        "read_ms": crate::runtime::elapsed_millis_u64(started),
                    }),
                );
            }
            total = total.saturating_add(chunk.len());
            ensure!(
                total <= MAX_STREAM_BYTES,
                "Codex model stream exceeds size limit"
            );
            buffer.extend_from_slice(&chunk);
            while let Some(end) = buffer.iter().position(|byte| *byte == b'\n') {
                let line = String::from_utf8(buffer.drain(..=end).collect())
                    .context("invalid Codex stream encoding")?;
                let line = line.trim_end_matches(['\r', '\n']);
                if line.is_empty() {
                    if !data.is_empty() {
                        let event: Value = serde_json::from_str(&data)
                            .context("invalid Codex model event JSON")?;
                        data.clear();
                        if first_event {
                            first_event = false;
                            publish_model_audit(
                                progress,
                                "native_model_transport",
                                json!({
                                    "request_id": request_id, "phase": "first_sse_event",
                                    "read_ms": crate::runtime::elapsed_millis_u64(started),
                                }),
                            );
                        }
                        if let Some(usage) =
                            event.pointer("/response/usage").filter(|v| v.is_object())
                        {
                            publish_model_audit(
                                progress,
                                "native_model_usage",
                                json!({
                                    "request_id": request_id,
                                    "response_id": event.pointer("/response/id"),
                                    "protocol": "openai_responses",
                                    "complete": matches!(event["type"].as_str(), Some("response.completed" | "response.incomplete" | "response.failed")),
                                    "status": event.pointer("/response/status"),
                                    "usage": usage,
                                }),
                            );
                        }
                        if let Some(response) =
                            state.event(&event, progress, &self.model, &self.effort)?
                        {
                            return state.finish(response);
                        }
                    }
                } else if let Some(value) = line.strip_prefix("data:") {
                    data.push_str(value.strip_prefix(' ').unwrap_or(value));
                    data.push('\n');
                }
                ensure!(
                    data.len() <= MAX_EVENT_BYTES,
                    "Codex model event exceeds size limit"
                );
            }
            ensure!(
                buffer.len() <= MAX_EVENT_BYTES,
                "Codex model event exceeds size limit"
            );
        }
        bail!("Codex model stream ended before response.completed; no tools were executed")
    }
}

fn response_usage(response: &Value) -> ProviderCallUsage {
    let usage = &response["usage"];
    let input = usage["input_tokens"].as_u64().unwrap_or(0);
    let cached = usage
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(input);
    let written = usage
        .pointer("/input_tokens_details/cache_write_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(input - cached);
    let output = usage["output_tokens"].as_u64().unwrap_or(0);
    ProviderCallUsage {
        input_tokens: input - cached - written,
        cached_input_tokens: cached,
        cache_creation_input_tokens: written,
        output_tokens: output,
        total_tokens: input.saturating_add(output),
        context_tokens: Some(input),
        ..Default::default()
    }
}

fn publish_model_audit(
    progress: Option<&UnboundedSender<ProviderProgress>>,
    kind: &str,
    payload: Value,
) {
    if let Some(progress) = progress {
        let _ = progress.send(ProviderProgress::ProviderEvent {
            kind: kind.into(),
            payload,
            raw_payload: Box::new(None),
            stream_channel: None,
            content_text: None,
            provider_item_id: None,
            tool_use_id: None,
            tool_name: None,
            model: None,
            effort: None,
        });
    }
}

async fn check_subscription_response(response: reqwest::Response) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = tokio::time::timeout(
        Duration::from_secs(5),
        super::read_provider_error_response_text(response),
    )
    .await;
    let body = match body {
        Ok(Ok(body)) => serde_json::from_str::<Value>(&body).unwrap_or(Value::Null),
        _ => Value::Null,
    };
    bail!(subscription_failure_message(
        body.get("error"),
        Some(status),
        retry_after.as_deref()
    ))
}

#[derive(Debug)]
struct TerminalResponseFailure {
    message: String,
    retryable: bool,
}

impl std::fmt::Display for TerminalResponseFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TerminalResponseFailure {}

fn subscription_failure_message(
    error: Option<&Value>,
    status: Option<reqwest::StatusCode>,
    retry_after: Option<&str>,
) -> String {
    let error = error.unwrap_or(&Value::Null);
    let codes = [error["code"].as_str(), error["type"].as_str()];
    let limited = status == Some(reqwest::StatusCode::TOO_MANY_REQUESTS)
        || codes.iter().any(|code| {
            matches!(
                code,
                Some("usage_limit_reached" | "rate_limit_exceeded" | "insufficient_quota")
            )
        });
    let mut message = if limited {
        "Codex subscription usage or rate limit reached.".to_string()
    } else if codes.contains(&Some("cyber_policy")) {
        "Codex subscription request was blocked by OpenAI’s cybersecurity policy (cyber_policy). The provider refused this content; retrying the unchanged request will not resolve it.".to_string()
    } else if codes.contains(&Some("context_length_exceeded")) {
        "Codex context limit reached; compact the conversation before trying again.".to_string()
    } else if status == Some(reqwest::StatusCode::UNAUTHORIZED)
        && codes.contains(&Some("invalid_api_key"))
    {
        // ChatGPT accepted the refreshed login but its backend rejected its
        // own upstream key; reconnecting cannot fix a provider-side outage.
        "Codex backend rejected its own upstream credentials after your ChatGPT login was refreshed; this is an OpenAI outage, retry later.".to_string()
    } else if status == Some(reqwest::StatusCode::UNAUTHORIZED) {
        "Codex subscription authentication was rejected after recovery; reconnect Codex."
            .to_string()
    } else if status == Some(reqwest::StatusCode::FORBIDDEN) {
        "Codex subscription access was denied; check account and model access.".to_string()
    } else {
        "Codex subscription response did not complete.".to_string()
    };
    if let Some(status) = status {
        message.push_str(&format!(" HTTP {}.", status.as_u16()));
    }
    // Schema-known paths identify a rejected field without copying backend message
    // text, which may contain user content or account-specific details.
    let code = known_or_other(
        error["code"].as_str().or_else(|| error["type"].as_str()),
        &KNOWN_ERROR_CODES,
    );
    let param = safe_error_param(error["param"].as_str());
    if code != "unknown" || param != "unknown" {
        message.push_str(&format!(" Provider error: code={code}, param={param}."));
        // The provider names the offending field in its own message, and
        // without it a malformed request is undiagnosable from the outside:
        // `code` and `param` say *that* something is wrong, never *what*. It
        // is still not copied wholesale -- a provider message can quote the
        // value that was rejected, which may be the user's own text -- so
        // only the part describing the request's shape is kept and anything
        // value-like is elided.
        if let Some(detail) = structured_error_detail(error["message"].as_str()) {
            message.push_str(&format!(" The provider said: {detail}."));
        }
    }
    if limited {
        let retry_date = retry_after
            .and_then(|value| chrono::DateTime::parse_from_rfc2822(value).ok())
            .map(|time| time.with_timezone(&chrono::Utc));
        if let Some(seconds) = retry_after
            .and_then(|value| value.trim().parse::<u64>().ok())
            .or_else(|| {
                if retry_date.is_none() {
                    error["resets_in_seconds"].as_u64()
                } else {
                    None
                }
            })
        {
            message.push_str(&format!(
                " Provider-reported retry delay: {seconds} seconds."
            ));
        } else if let Some(reset) = retry_date.or_else(|| {
            error["resets_at"]
                .as_i64()
                .filter(|value| *value > 0)
                .and_then(|value| chrono::DateTime::from_timestamp(value, 0))
        }) {
            message.push_str(&format!(
                " Provider-reported reset: {}.",
                reset.format("%Y-%m-%d %H:%M:%S UTC")
            ));
        }
    }
    message
        .push_str(" No billing fallback was attempted; no tools from this response were executed.");
    message
}

#[derive(Default)]
struct ResponseState {
    calls: HashMap<String, (String, String, String)>,
    generating: HashSet<String>,
    described: HashSet<String>,
    action_parsers: HashMap<String, StreamedToolAction>,
    output: BTreeMap<u64, Value>,
    reasoning: String,
    reasoning_part: Option<(Option<String>, Option<u64>)>,
    reasoning_fragments: HashMap<(Option<String>, Option<u64>), String>,
}

impl ResponseState {
    fn event(
        &mut self,
        event: &Value,
        progress: Option<&UnboundedSender<ProviderProgress>>,
        model: &str,
        effort: &str,
    ) -> Result<Option<Value>> {
        let emit = |value| {
            if let Some(sender) = progress {
                let _ = sender.send(value);
            }
        };
        match event["type"].as_str().unwrap_or_default() {
            "response.output_item.added" if event["item"]["type"] == "function_call" => {
                let item = &event["item"];
                let id = item["id"].as_str().context("Codex tool item has no id")?;
                let call_id = item["call_id"]
                    .as_str()
                    .context("Codex tool item has no call id")?;
                let name = item["name"].as_str().unwrap_or_default();
                let arguments = item["arguments"].as_str().unwrap_or_default();
                self.calls
                    .insert(id.into(), (call_id.into(), name.into(), arguments.into()));
                if self.generating.insert(call_id.into()) {
                    emit(ProviderProgress::ToolCallGenerating {
                        id: Some(call_id.into()),
                    });
                }
                if !name.is_empty() {
                    emit(ProviderProgress::ToolCallStarted {
                        id: call_id.into(),
                        name: name.into(),
                        input: Value::Null,
                    });
                }
                if !self.described.contains(call_id)
                    && let Some(action) = self
                        .action_parsers
                        .entry(call_id.into())
                        .or_default()
                        .observe(arguments)
                {
                    self.described.insert(call_id.into());
                    emit(ProviderProgress::ToolCallAction {
                        id: Some(call_id.into()),
                        action,
                    });
                }
            }
            "response.function_call_arguments.delta" => {
                let delta = event["delta"].as_str().unwrap_or_default();
                if !delta.is_empty() {
                    let id = event["item_id"]
                        .as_str()
                        .context("Codex tool delta has no item id")?;
                    let (call_id, _, arguments) = self
                        .calls
                        .get_mut(id)
                        .context("Codex tool delta has no matching item")?;
                    if self.generating.insert(call_id.clone()) {
                        emit(ProviderProgress::ToolCallGenerating {
                            id: Some(call_id.clone()),
                        });
                    } else {
                        emit(ProviderProgress::ToolCallInputDelta {
                            id: Some(call_id.clone()),
                        });
                    }
                    arguments.push_str(delta);
                    if !self.described.contains(call_id)
                        && let Some(action) = self
                            .action_parsers
                            .entry(call_id.clone())
                            .or_default()
                            .observe(arguments)
                    {
                        self.described.insert(call_id.clone());
                        emit(ProviderProgress::ToolCallAction {
                            id: Some(call_id.clone()),
                            action,
                        });
                    }
                }
            }
            "response.output_text.delta" => {
                if let Some(text) = event["delta"].as_str().filter(|s| !s.is_empty()) {
                    emit(ProviderProgress::Bytes {
                        stream: ProviderProgressStream::Stdout,
                        chunk: text.as_bytes().to_vec(),
                    });
                }
            }
            "response.reasoning_summary_part.done" => {
                self.event(
                    &json!({"type":"response.reasoning_summary_text.done",
                        "item_id":event["item_id"], "summary_index":event["summary_index"],
                        "text":event["part"]["text"]}),
                    progress,
                    model,
                    effort,
                )?;
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_summary_text.done" => {
                let done = event["type"] == "response.reasoning_summary_text.done";
                let field = if done { "text" } else { "delta" };
                if let Some(text) = event[field].as_str().filter(|s| !s.is_empty()) {
                    let part = (
                        event["item_id"].as_str().map(str::to_owned),
                        event["summary_index"].as_u64(),
                    );
                    let received = self.reasoning_fragments.entry(part.clone()).or_default();
                    let text = if done {
                        text.strip_prefix(received.as_str()).unwrap_or("")
                    } else {
                        text
                    };
                    if text.is_empty() {
                        return Ok(None);
                    }
                    received.push_str(text);
                    let text = if self
                        .reasoning_part
                        .as_ref()
                        .is_some_and(|last| last != &part)
                        && !self.reasoning.is_empty()
                    {
                        let trailing = self
                            .reasoning
                            .bytes()
                            .rev()
                            .take_while(|byte| *byte == b'\n')
                            .count();
                        let leading = text.bytes().take_while(|byte| *byte == b'\n').count();
                        let needed = 2usize.saturating_sub(trailing + leading);
                        if needed > 0 {
                            format!("{}{text}", "\n".repeat(needed))
                        } else {
                            text.to_owned()
                        }
                    } else {
                        text.to_owned()
                    };
                    self.reasoning_part = Some(part);
                    self.reasoning.push_str(&text);
                    emit(ProviderProgress::ProviderEvent {
                        kind: "reasoning_delta".into(),
                        payload: json!({"text": text}),
                        raw_payload: Box::new(None),
                        stream_channel: Some("reasoning".into()),
                        content_text: Some(text),
                        provider_item_id: event["item_id"].as_str().map(str::to_owned),
                        tool_use_id: None,
                        tool_name: None,
                        model: Some(model.into()),
                        effort: Some(effort.into()),
                    });
                }
            }
            "response.output_item.added" | "response.output_item.done"
                if event["item"]["type"] == "reasoning" =>
            {
                let done = event["type"] == "response.output_item.done";
                let completed_before = done
                    && event["output_index"]
                        .as_u64()
                        .is_some_and(|index| self.output.contains_key(&index));
                let snapshot_id = event["item"]["id"].as_str().filter(|_| completed_before);
                let summary_changed = completed_before
                    && event["output_index"].as_u64().is_some_and(|index| {
                        self.output[&index]["summary"] != event["item"]["summary"]
                    });
                if done && let Some(summary) = event["item"]["summary"].as_array() {
                    for (index, part) in summary.iter().enumerate() {
                        if let Some(text) = part["text"].as_str() {
                            self.event(
                                &json!({"type":"response.reasoning_summary_text.done",
                                    "item_id":event["item"]["id"],
                                    "summary_index":index,"text":text}),
                                if snapshot_id.is_some() {
                                    None
                                } else {
                                    progress
                                },
                                model,
                                effort,
                            )?;
                        }
                    }
                }
                if done {
                    let index = event["output_index"]
                        .as_u64()
                        .context("Codex output item has no index")?;
                    self.output.insert(index, event["item"].clone());
                }
                if completed_before {
                    if summary_changed && let Some(id) = snapshot_id {
                        let text = event["item"]["summary"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|part| part["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n");
                        if !text.is_empty() {
                            publish_model_audit(
                                progress,
                                "reasoning_snapshot",
                                json!({
                                    "reasoning_id": id, "text": text, "complete": true
                                }),
                            );
                        }
                    }
                    return Ok(None);
                }
                emit(ProviderProgress::ProviderEvent {
                    kind: if done {
                        "item/completed:reasoning"
                    } else {
                        "item/started:reasoning"
                    }
                    .into(),
                    payload: json!({"item": {"type":"reasoning", "id":event["item"]["id"]}}),
                    raw_payload: Box::new(None),
                    stream_channel: Some("reasoning".into()),
                    content_text: None,
                    provider_item_id: event["item"]["id"].as_str().map(str::to_owned),
                    tool_use_id: None,
                    tool_name: None,
                    model: Some(model.into()),
                    effort: Some(effort.into()),
                });
            }
            "response.output_item.done" => {
                let index = event["output_index"]
                    .as_u64()
                    .context("Codex output item has no index")?;
                self.output.insert(index, event["item"].clone());
            }
            "response.completed" | "response.incomplete"
                if event["type"] == "response.completed"
                    || response_hit_output_limit(&event["response"]) =>
            {
                if let Some(output) = event["response"]["output"].as_array() {
                    for (index, item) in output.iter().enumerate() {
                        if item["type"] == "reasoning" {
                            self.event(
                                &json!({"type":"response.output_item.done",
                                    "output_index":index, "item":item}),
                                progress,
                                model,
                                effort,
                            )?;
                        }
                    }
                }
                return Ok(Some(event["response"].clone()));
            }
            "response.failed" | "response.incomplete" | "error" => {
                let error = event
                    .pointer("/response/error")
                    .filter(|error| error.is_object())
                    .or_else(|| event.get("error").filter(|error| error.is_object()))
                    .or_else(|| (event["type"] == "error").then_some(event));
                let code = error
                    .and_then(|error| error["code"].as_str().or_else(|| error["type"].as_str()));
                let retryable = matches!(
                    code,
                    Some("server_error" | "internal_error" | "service_unavailable")
                ) || code.is_none_or(|code| {
                    !KNOWN_ERROR_CODES.contains(&code)
                        && !matches!(
                            code,
                            "usage_limit_reached"
                                | "rate_limit_exceeded"
                                | "insufficient_quota"
                                | "content_filter"
                        )
                });
                let retryable = retryable
                    && event
                        .pointer("/response/incomplete_details/reason")
                        .and_then(Value::as_str)
                        .is_none();
                publish_model_audit(
                    progress,
                    "native_model_terminal_failure",
                    json!({
                        "event_type": event["type"].as_str(),
                        "code": known_or_other(code, &KNOWN_ERROR_CODES),
                        "retryable": retryable,
                    }),
                );
                return Err(TerminalResponseFailure {
                    message: {
                        let mut message = subscription_failure_message(error, None, None);
                        if retryable {
                            message.push_str(" Provider terminal failure is retryable.");
                        }
                        message
                    },
                    retryable,
                }
                .into());
            }
            _ => {}
        }
        Ok(None)
    }

    fn finish(self, mut response: Value) -> Result<(ModelMessage, Value)> {
        ensure!(
            response["status"] == "completed" || response_hit_output_limit(&response),
            "Codex model response was not completed ({})",
            response_failure_detail(&response, None)
        );
        let output = response["output"]
            .as_array()
            .filter(|items| !items.is_empty())
            .cloned()
            .unwrap_or_else(|| self.output.into_values().collect());
        let mut content = String::new();
        let mut calls = Vec::new();
        let mut ids = HashSet::new();
        for item in &output {
            match item["type"].as_str() {
                Some("message") => {
                    if let Some(blocks) = item["content"].as_array() {
                        for block in blocks {
                            if let Some(text) =
                                block["text"].as_str().or_else(|| block["refusal"].as_str())
                            {
                                content.push_str(text);
                            }
                        }
                    }
                }
                Some("function_call") => {
                    let id = item["call_id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .context("Codex tool has no call id")?;
                    ensure!(ids.insert(id), "Codex returned duplicate tool call ids");
                    let name = item["name"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .context("Codex tool has no name")?;
                    let arguments = item["arguments"]
                        .as_str()
                        .context("Codex tool has no arguments")?;
                    let parsed: Value = serde_json::from_str(arguments)
                        .context("Codex tool arguments are incomplete")?;
                    ensure!(parsed.is_object(), "Codex tool arguments must be an object");
                    calls.push(ModelToolCall::function(
                        id.into(),
                        name.into(),
                        arguments.into(),
                    ));
                }
                Some("reasoning") => {}
                Some("compaction") => {
                    ensure!(
                        item["encrypted_content"]
                            .as_str()
                            .is_some_and(|value| !value.is_empty()),
                        "Codex compaction has no encrypted continuation"
                    );
                }
                _ => bail!("Codex returned an unsupported output item; no tools were executed"),
            }
        }
        // A reply cut at `max_output_tokens` before any text or tool call was
        // emitted spent its whole budget on reasoning. That is a resumable
        // length stop, not an empty answer: keeping it lets the harness
        // continue from the preserved reasoning instead of failing the turn.
        ensure!(
            !content.is_empty()
                || output.iter().any(|item| item["type"] == "compaction")
                || !calls.is_empty()
                || response_hit_output_limit(&response)
                // A valid empty message can be a notification-only no-op.
                // The Borg loop owns whether this turn owes a visible reply.
                || response_completed_without_answer_items(&response, &output)
                || (!output.is_empty() && output.iter().all(empty_output_message)),
            "Codex returned no answer or tool calls ({})",
            response_failure_detail(&response, Some(&output))
        );
        response["output"] = json!(output);
        Ok((
            ModelMessage::Assistant {
                content: (!content.is_empty()).then_some(content),
                reasoning_content: (!self.reasoning.is_empty()).then_some(self.reasoning),
                reasoning_details: None,
                provider_state: Some(ModelProviderState::OpenAiResponses {
                    output,
                    account_identity: None,
                    request_model: None,
                    request_effort: None,
                    effective_effort: None,
                }),
                tool_calls: calls,
            },
            response,
        ))
    }
}

/// A tool result on the Responses wire. Images travel in a following user
/// message while the function call output remains text.
fn function_call_output(
    tool_call_id: &str,
    content: &str,
    attachments: &[borg_core::ModelInputAttachment],
) -> Result<(Value, Option<Value>)> {
    let mut output = json!({
        "type": "function_call_output", "call_id": tool_call_id, "output": content
    });
    if attachments.is_empty() {
        return Ok((output, None));
    }
    let mut blocks = Vec::with_capacity(attachments.len());
    let mut invalid = 0;
    for attachment in attachments {
        ensure!(
            attachment.media_type.starts_with("image/"),
            "Codex model tool attachment must be an image"
        );
        let (media_type, data) =
            crate::image_tiles::fit(&attachment.media_type, &attachment.data_base64, u32::MAX);
        if !image_decodes(&data) {
            invalid += 1;
            continue;
        }
        blocks.push(json!({
            "type": "input_image",
            "image_url": format!("data:{media_type};base64,{data}")
        }));
    }
    if invalid > 0 {
        output["output"] = json!(format!(
            "{content}\n\n[{invalid} attached image(s) could not be decoded. Regenerate the image and attach it again.]"
        ));
    }
    Ok((output, (!blocks.is_empty()).then_some(Value::Array(blocks))))
}

fn image_decodes(data_base64: &str) -> bool {
    base64::engine::general_purpose::STANDARD
        .decode(data_base64)
        .is_ok_and(|bytes| image::load_from_memory(&bytes).is_ok())
}

/// Response statuses Borg recognises; anything else is reported as `other`.
const KNOWN_STATUSES: [&str; 6] = [
    "completed",
    "incomplete",
    "failed",
    "in_progress",
    "queued",
    "cancelled",
];
/// `incomplete_details.reason` values Borg recognises.
const KNOWN_INCOMPLETE_REASONS: [&str; 2] = ["max_output_tokens", "content_filter"];
/// The output item types [`ResponseState::finish`] handles. Any other type is
/// counted as `other`, which still shows that an unsupported item arrived
/// without repeating whatever the backend called it.
const KNOWN_ITEM_TYPES: [&str; 3] = ["message", "function_call", "reasoning"];
const KNOWN_ERROR_CODES: [&str; 17] = [
    "server_error",
    "internal_error",
    "service_unavailable",
    "invalid_api_key",
    "invalid_value",
    "invalid_type",
    "invalid_request_error",
    "missing_required_parameter",
    "unknown_parameter",
    "model_not_found",
    "context_length_exceeded",
    "unsupported_value",
    "usage_limit_reached",
    "rate_limit_exceeded",
    "insufficient_quota",
    "content_filter",
    "cyber_policy",
];
const KNOWN_ERROR_PARAMS: [&str; 15] = [
    "reasoning.effort",
    "model",
    "input",
    "tools",
    "instructions",
    "text.format",
    "max_output_tokens",
    "service_tier",
    "prompt_cache_key",
    "include",
    "tool_choice",
    "parallel_tool_calls",
    "store",
    "stream",
    "reasoning.summary",
];

/// Keep schema-known request paths, never provider-supplied values or keys.
fn safe_error_param(value: Option<&str>) -> &str {
    let Some(param) = value else { return "unknown" };
    if KNOWN_ERROR_PARAMS.contains(&param)
        || matches!(param, "text.verbosity" | "reasoning.context")
    {
        return param;
    }
    let Some(mut path) = param
        .strip_prefix("input")
        .filter(|rest| rest.starts_with('['))
    else {
        return "other";
    };
    if param.len() > 160 {
        return "other";
    }
    while !path.is_empty() {
        if let Some(index) = path.strip_prefix('[') {
            let Some(end) = index.find(']') else {
                return "other";
            };
            if end == 0 || end > 6 || !index[..end].bytes().all(|b| b.is_ascii_digit()) {
                return "other";
            }
            path = &index[end + 1..];
        } else if let Some(field) = path.strip_prefix('.') {
            let end = field.find(['.', '[']).unwrap_or(field.len());
            if !matches!(
                &field[..end],
                "type"
                    | "role"
                    | "content"
                    | "text"
                    | "image_url"
                    | "detail"
                    | "encrypted_content"
                    | "summary"
                    | "status"
                    | "id"
                    | "call_id"
                    | "name"
                    | "arguments"
                    | "output"
                    | "reasoning"
                    | "effort"
                    | "tools"
                    | "parameters"
                    | "description"
                    | "format"
                    | "verbosity"
            ) {
                return "other";
            }
            path = &field[end..];
        } else {
            return "other";
        }
    }
    param
}

#[cfg(test)]
mod safe_error_param_tests {
    use super::safe_error_param;

    #[test]
    fn failure_reports_the_indexed_field_but_not_the_rejected_value() {
        let error = serde_json::json!({"code":"unsupported_value", "param":"input[3].type",
            "message":"Unsupported value: 'private-account-content'."});
        let message = super::subscription_failure_message(
            Some(&error),
            Some(reqwest::StatusCode::BAD_REQUEST),
            None,
        );
        assert!(message.contains("code=unsupported_value, param=input[3].type"));
        assert!(!message.contains("private-account-content"));
    }

    #[test]
    fn indexed_schema_fields_survive_without_exposing_unknown_keys_or_values() {
        for path in [
            "input[3].type",
            "input[12].content[0].type",
            "input[0].encrypted_content",
            "text.verbosity",
            "reasoning.context",
            "reasoning.effort",
        ] {
            assert_eq!(safe_error_param(Some(path)), path);
        }
        for unsafe_path in [
            "private-account",
            "input[0].private_account",
            "input[secret].type",
            "input[0].type: private-token",
            "input[0].",
            "input[0]private",
            "input[].type",
        ] {
            assert_eq!(safe_error_param(Some(unsafe_path)), "other");
        }
        assert_eq!(
            safe_error_param(Some(&format!("input{}", "[0]".repeat(60)))),
            "other"
        );
        assert_eq!(safe_error_param(None), "unknown");
    }
}

/// Reduce a backend string to a known token. Unrecognised values collapse to
/// `other` and missing ones to `unknown`, so no backend-controlled text ever
/// reaches the error message.
/// A provider error message with the value quoted inside it removed.
///
/// OpenAI's shape errors read like `Invalid value: 'x' at
/// 'input[3].content[0].type'`, naming the field that made the request
/// unusable. The path is what makes the failure fixable; the value is
/// the one thing that may be the user's own conversation, so every
/// quoted span is dropped. The rest is whitespace-collapsed and bounded.
///
/// Not every message is shaped like that, and requiring one to be is how
/// this ended up reporting nothing: a guard that looked for the literal
/// path marker silently discarded the very errors it was added to
/// explain. So any message is reported, and the scrubbing is what keeps
/// that safe rather than a guess about the format.
fn structured_error_detail(message: Option<&str>) -> Option<String> {
    const MAX: usize = 200;
    let message = message?.trim();
    if message.is_empty() {
        return None;
    }
    // Only a message that names a field is reported. Any other provider
    // message can be the sensitive part: a rate-limit refusal reads
    // "private-account private-token", and quoting it back is exactly what
    // refusing to copy the message was for. A shape error is the one case
    // where the text describes the request's structure rather than its
    // contents, and the one case that is diagnosable.
    let leading = message
        .split('\'')
        .next()
        .unwrap_or_default()
        .trim()
        .trim_end_matches(':')
        .trim();
    let mut paths = Vec::new();
    let mut quoted = false;
    let mut span = String::new();
    for character in message.chars() {
        match character {
            '\'' => {
                if quoted && looks_like_field_path(&span) {
                    paths.push(span.clone());
                }
                span.clear();
                quoted = !quoted;
            }
            _ if quoted => span.push(character),
            _ => {}
        }
    }
    if quoted && looks_like_field_path(&span) {
        paths.push(span);
    }
    if paths.is_empty() {
        return None;
    }
    let mut detail = leading.to_string();
    for path in paths {
        if !detail.is_empty() {
            detail.push(' ');
        }
        detail.push_str(&path);
    }
    Some(detail.chars().take(MAX).collect())
}

/// A quoted span that names a field, rather than one that quotes a value.
///
/// OpenAI writes the diagnostic path in quotes: at 'input[3].content[0].type'.
/// That is the whole reason to report the message, and dropping it -- treating
/// every quoted span as user content -- left code and param as the only
/// evidence, which is what the message was added to end. A path is an
/// identifier: letters, digits, underscores, and the index and key separators,
/// and nothing else. A value that merely contains a dot is not a path.
fn looks_like_field_path(span: &str) -> bool {
    !span.is_empty()
        && span
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '[' | ']'))
        && (span.contains('[') || span.contains('.'))
}

#[cfg(test)]
mod structured_error_detail_tests {
    use super::structured_error_detail;

    /// The point of the helper: the field path survives, the rejected value
    /// does not. A provider message quoting the user's own conversation back
    /// at us is the exact leak the redaction exists to prevent.
    #[test]
    fn a_shape_error_keeps_the_path_and_drops_the_value() {
        let detail = structured_error_detail(Some(
            "Invalid value: 'my private prompt' at 'input[3].content[0].type'.",
        ))
        .expect("a path is present");
        assert!(
            detail.contains("input[3].content[0].type"),
            "the field path is the diagnostic: {detail}"
        );
        assert!(
            !detail.contains("my private prompt"),
            "the rejected value may be the user's own text: {detail}"
        );
        assert!(detail.chars().count() <= 200, "bounded: {detail}");
    }

    /// A message that is nothing but a quoted value leaves no shape to
    /// report, and repeating `Invalid value:` teaches nobody anything. A
    /// message with no quotes at all is kept: it cannot be quoting the
    /// user's text back, and it is the only evidence there is.
    #[test]
    fn only_a_message_naming_a_field_is_reported() {
        // No field named: nothing to diagnose, and the text is exactly the
        // part that may carry account or user detail.
        assert_eq!(
            structured_error_detail(Some("Invalid value: 'secret'.")),
            None
        );
        assert_eq!(
            structured_error_detail(Some("The model is overloaded.")),
            None,
            "an unremarkable message is not worth re-quoting"
        );
        assert_eq!(structured_error_detail(Some("   ")), None);
        assert_eq!(structured_error_detail(None), None);
    }

    /// A value that merely contains a dot is still a value. The first cut of
    /// the field-path rule used a bare dot or bracket as the test, which let
    /// exactly that through.
    #[test]
    fn a_dotted_value_is_still_redacted() {
        let detail = structured_error_detail(Some(
            "Invalid value: 'private-token' at 'input[0].content'.",
        ))
        .expect("a path is present");
        assert!(detail.contains("input[0].content"), "{detail}");
        assert!(!detail.contains("private-token"), "{detail}");
    }
}

fn known_or_other(value: Option<&str>, allowed: &[&'static str]) -> &'static str {
    match value {
        Some(value) => allowed
            .iter()
            .find(|candidate| **candidate == value)
            .copied()
            .unwrap_or("other"),
        None => "unknown",
    }
}

/// Structured detail for the guards that fail a turn in [`ResponseState::finish`].
/// A turn that dies there records no usage and no status anywhere, so after the
/// fact the incident cannot be told apart from a refusal, a reasoning-only stop
/// or a dropped stream. Every string here is mapped through a fixed allowlist by
/// [`known_or_other`] and every number is a token count, so the message cannot
/// carry reasoning (plaintext or encrypted), message text, tool arguments, call
/// ids, tool names, account identity or any other backend-controlled text.
/// `output` is the reconciled item list where the caller already has one,
/// otherwise the response's own array is borrowed.
fn response_failure_detail<'a>(response: &'a Value, output: Option<&'a [Value]>) -> String {
    let output = output
        .or_else(|| response["output"].as_array().map(Vec::as_slice))
        .unwrap_or_default();
    let mut parts = vec![format!(
        "status={}",
        known_or_other(response["status"].as_str(), &KNOWN_STATUSES)
    )];
    if let Some(reason) = response.pointer("/incomplete_details/reason") {
        parts.push(format!(
            "incomplete_reason={}",
            known_or_other(reason.as_str(), &KNOWN_INCOMPLETE_REASONS)
        ));
    }
    parts.push(format!("output_items={}", output.len()));
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for item in output {
        *counts
            .entry(known_or_other(item["type"].as_str(), &KNOWN_ITEM_TYPES))
            .or_default() += 1;
    }
    if !counts.is_empty() {
        let types = counts
            .iter()
            .map(|(name, count)| format!("{name}={count}"))
            .collect::<Vec<_>>()
            .join(",");
        parts.push(format!("item_types[{types}]"));
    }
    for (label, pointer) in [
        ("input_tokens", "/usage/input_tokens"),
        (
            "cached_input_tokens",
            "/usage/input_tokens_details/cached_tokens",
        ),
        ("output_tokens", "/usage/output_tokens"),
        (
            "reasoning_tokens",
            "/usage/output_tokens_details/reasoning_tokens",
        ),
    ] {
        if let Some(value) = response.pointer(pointer).and_then(Value::as_u64) {
            parts.push(format!("{label}={value}"));
        }
    }
    parts.join(" ")
}

fn empty_output_message(item: &Value) -> bool {
    item["type"] == "message"
        && item["content"].as_array().is_some_and(|blocks| {
            blocks
                .iter()
                .all(|block| block["type"] == "output_text" && block["text"].as_str() == Some(""))
        })
}

// A completed empty message after encrypted reasoning can resume from that
// reasoning just like an output-limit stop. A silent message without replayable
// reasoning is a terminal stop, not a continuation.
fn response_completed_without_answer_items(response: &Value, output: &[Value]) -> bool {
    response["status"] == "completed"
        && output.iter().any(|item| {
            item["type"] == "reasoning"
                && item["encrypted_content"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
        })
        && output.iter().any(|item| item["type"] == "message")
        && output.iter().all(|item| match item["type"].as_str() {
            Some("reasoning") => true,
            Some("message") => item["content"].as_array().is_some_and(|blocks| {
                blocks.iter().all(|block| {
                    block["text"].as_str().unwrap_or_default().is_empty()
                        && block["refusal"].as_str().unwrap_or_default().is_empty()
                })
            }),
            _ => false,
        })
}

fn response_completed_without_answer(response: &Value) -> bool {
    response["output"]
        .as_array()
        .is_some_and(|output| response_completed_without_answer_items(response, output))
}

fn response_hit_output_limit(response: &Value) -> bool {
    response["status"] == "incomplete"
        && response
            .pointer("/incomplete_details/reason")
            .and_then(Value::as_str)
            == Some("max_output_tokens")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{mpsc, oneshot};

    #[test]
    fn routing_cookies_never_store_authentication_or_cross_endpoint_boundaries() {
        let jar = RoutingCookies::default();
        let url = reqwest::Url::parse(ENDPOINT).unwrap();
        let headers = [
            HeaderValue::from_static("__oailb=route; Secure; Path=/"),
            HeaderValue::from_static("__cf_bm=infra; Secure; Path=/"),
            HeaderValue::from_static("session=private; Secure; Path=/"),
            HeaderValue::from_static("__Secure-next-auth.session-token=private; Secure; Path=/"),
        ];
        jar.set_cookies(&mut headers.iter(), &url);
        let value = jar.cookies(&url).unwrap();
        assert!(value.is_sensitive());
        let text = value.to_str().unwrap();
        assert!(text.contains("__oailb=route") && text.contains("__cf_bm=infra"));
        assert!(!text.contains("private") && !text.contains("session"));
        for endpoint in [
            API_ENDPOINT,
            "http://chatgpt.com/backend-api/codex/responses",
            "https://other.chatgpt.com/",
        ] {
            let other = reqwest::Url::parse(endpoint).unwrap();
            assert!(jar.cookies(&other).is_none());
            let empty = RoutingCookies::default();
            empty.set_cookies(&mut headers.iter(), &other);
            assert!(empty.cookies(&url).is_none());
        }
    }

    #[test]
    fn lite_prefix_and_effort_updates_survive_restart_without_rewriting_history() {
        let mut capabilities: ModelCapabilities = serde_json::from_value(json!({
            "slug":"model", "supported_reasoning_levels":[], "use_responses_lite":true,
            "supports_reasoning_effort_updates":true, "default_reasoning_summary":"none",
            "support_verbosity":true, "default_verbosity":"low",
        }))
        .unwrap();
        let mut provider = CodexModelProvider {
            model: "model".into(),
            effort: "low".into(),
        };
        let mut request = ModelTurnRequest {
            messages: vec![
                ModelMessage::System {
                    content: "stable instructions".into(),
                },
                ModelMessage::user("first"),
            ],
            tools: vec![
                super::super::ModelToolDefinition::new(
                    "inspect",
                    "Read a file",
                    json!({"type":"object"}),
                )
                .unwrap(),
            ],
            request_id: Some("request".into()),
            session_id: Some("session".into()),
            prompt_cache_key: Some("cache".into()),
            turn_routing: Default::default(),
            fast: false,
            ultrafast: false,
            output_schema: Some(json!({"type":"object"})),
        };
        let first = provider
            .request_body_with_capabilities(&request, Some(&capabilities), true)
            .unwrap();
        assert_eq!(first["instructions"], "");
        assert!(first.get("tools").is_none());
        assert_eq!(first["input"][0]["type"], "additional_tools");
        assert_eq!(first["input"][1]["role"], "developer");
        assert_eq!(
            first["input"][1]["content"][0]["text"],
            "stable instructions"
        );
        assert_eq!(
            first["reasoning"],
            json!({"effort":"low", "context":"all_turns", "summary":"detailed"})
        );
        assert!(
            first.get("stream_options").is_none(),
            "default summary delivery must not opt into experimental concurrent cutoff"
        );
        assert_eq!(first["text"]["verbosity"], "low");
        assert_eq!(first["text"]["format"]["type"], "json_schema");
        let output = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]});
        let reply = |effort: &str| ModelMessage::Assistant {
            content: Some("done".into()),
            reasoning_content: None,
            reasoning_details: None,
            tool_calls: vec![],
            provider_state: Some(ModelProviderState::OpenAiResponses {
                output: vec![output.clone()],
                account_identity: Some("account".into()),
                request_model: Some("model".into()),
                request_effort: Some("low".into()),
                effective_effort: Some(effort.into()),
            }),
        };
        request.messages.push(reply("low"));
        request.messages.push(ModelMessage::user("second"));
        provider.effort = "high".into();
        let changed = provider
            .request_body_with_capabilities(&request, Some(&capabilities), true)
            .unwrap();
        let prefix = first["input"].as_array().unwrap();
        assert_eq!(
            &changed["input"].as_array().unwrap()[..prefix.len()],
            prefix
        );
        assert_eq!(changed["reasoning"]["effort"], "low");
        assert_eq!(
            changed["input"].as_array().unwrap().last().unwrap(),
            &json!({"type":"configuration_update","reasoning":{"effort":"high"}})
        );
        request.messages.push(reply("high"));
        request.messages.push(ModelMessage::user("after restart"));
        request.messages =
            serde_json::from_slice(&serde_json::to_vec(&request.messages).unwrap()).unwrap();
        let restarted = CodexModelProvider {
            model: "model".into(),
            effort: "high".into(),
        }
        .request_body_with_capabilities(&request, Some(&capabilities), true)
        .unwrap();
        let previous = changed["input"].as_array().unwrap();
        assert_eq!(
            &restarted["input"].as_array().unwrap()[..previous.len()],
            previous
        );
        assert_eq!(restarted["reasoning"], changed["reasoning"]);
        assert_eq!(restarted["input"][previous.len()], output);
        request.session_id = Some("fork-session".into());
        let forked = provider
            .request_body_with_capabilities(&request, Some(&capabilities), true)
            .unwrap();
        assert_eq!(forked["input"], restarted["input"]);
        capabilities.use_responses_lite = false;
        capabilities.supports_reasoning_effort_updates = false;
        capabilities.supports_reasoning_summary_parameter = false;
        let classic = provider
            .request_body_with_capabilities(&request, Some(&capabilities), true)
            .unwrap();
        assert_eq!(classic["parallel_tool_calls"], true);
        assert_eq!(classic["instructions"], "stable instructions");
        assert_eq!(classic["reasoning"], json!({"effort":"high"}));
        assert!(
            classic["input"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["type"] != "configuration_update")
        );
        assert!(
            matches!(&request.messages[4], ModelMessage::Assistant { provider_state: Some(ModelProviderState::OpenAiResponses { effective_effort: Some(effort), .. }), .. } if effort == "high")
        );
    }

    #[test]
    fn compaction_replay_preserves_effort_and_orders_required_updates_after_it() {
        let capabilities: ModelCapabilities = serde_json::from_value(json!({
            "slug":"gpt-6.1-sol", "supported_reasoning_levels":[],
            "use_responses_lite":true, "supports_reasoning_effort_updates":true,
            "default_reasoning_summary":"none",
        }))
        .unwrap();
        let provider = CodexModelProvider {
            model: "gpt-6.1-sol".into(),
            effort: "high".into(),
        };
        let request = ModelTurnRequest {
            messages: vec![
                ModelMessage::System {
                    content: "stable instructions".into(),
                },
                ModelMessage::Assistant {
                    content: None,
                    reasoning_content: None,
                    reasoning_details: None,
                    tool_calls: vec![],
                    provider_state: Some(ModelProviderState::OpenAiResponses {
                        output: vec![
                            json!({"type":"compaction","encrypted_content":"opaque-continuation"}),
                        ],
                        account_identity: Some("account".into()),
                        request_model: Some("gpt-6.1-sol".into()),
                        request_effort: Some("high".into()),
                        effective_effort: Some("high".into()),
                    }),
                },
                ModelMessage::user("continue approved work"),
            ],
            tools: vec![],
            request_id: None,
            session_id: Some("session".into()),
            prompt_cache_key: Some("cache".into()),
            turn_routing: Default::default(),
            fast: false,
            ultrafast: false,
            output_schema: None,
        };
        let body = provider
            .request_body_with_capabilities(&request, Some(&capabilities), true)
            .unwrap();
        assert_eq!(body["model"], "gpt-6.1-sol");
        assert_eq!(
            body["reasoning"],
            json!({"effort":"high","context":"all_turns","summary":"detailed"})
        );
        assert_eq!(body["input"][2]["type"], "compaction");
        assert!(
            body["input"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["type"] != "configuration_update")
        );
        assert!(body.get("service_tier").is_none());

        let mut changed = request;
        if let ModelMessage::Assistant {
            provider_state:
                Some(ModelProviderState::OpenAiResponses {
                    effective_effort, ..
                }),
            ..
        } = &mut changed.messages[1]
        {
            *effective_effort = Some("xhigh".into());
        }
        let provider = CodexModelProvider {
            effort: "xhigh".into(),
            ..provider
        };
        let body = provider
            .request_body_with_capabilities(&changed, Some(&capabilities), true)
            .unwrap();
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["input"][2]["type"], "compaction");
        assert_eq!(
            body["input"][3],
            json!({
                "type":"configuration_update", "reasoning":{"effort":"xhigh"}
            })
        );
        assert_eq!(
            body["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["type"] == "configuration_update")
                .count(),
            1
        );
    }

    #[test]
    fn account_switch_replays_borg_history_without_foreign_continuation() {
        let provider = CodexModelProvider {
            model: "test-model".into(),
            effort: "low".into(),
        };
        for origin in [None, Some("account-a"), Some("account-b")] {
            let output =
                vec![json!({"type":"reasoning", "encrypted_content":"opaque-account-state"})];
            let mut request = ModelTurnRequest {
                fast: false,
                ultrafast: false,
                request_id: None,
                session_id: Some("same-borg-session".into()),
                prompt_cache_key: None,
                turn_routing: Default::default(),
                tools: vec![],
                output_schema: None,
                messages: vec![
                    ModelMessage::user("keep the task"),
                    ModelMessage::Assistant {
                        content: Some("running the tool".into()),
                        reasoning_content: None,
                        reasoning_details: None,
                        provider_state: Some(ModelProviderState::OpenAiResponses {
                            output: output.clone(),
                            account_identity: origin.map(str::to_owned),
                            request_model: None,
                            request_effort: None,
                            effective_effort: None,
                        }),
                        tool_calls: vec![ModelToolCall::function(
                            "call-1".into(),
                            "exec".into(),
                            "{}".into(),
                        )],
                    },
                    ModelMessage::tool("call-1", "the result"),
                ],
            };
            let body = provider
                .request_body_for_account(&mut request, "account-b", None, true)
                .unwrap();
            let input = body["input"].as_array().unwrap();
            assert_eq!(input[0]["content"][0]["text"], "keep the task");
            assert_eq!(input.last().unwrap()["output"], "the result");
            if origin == Some("account-b") {
                assert_eq!(input[1], output[0]);
            } else {
                assert_eq!(input[1]["content"][0]["text"], "running the tool");
                assert_eq!(input[2]["call_id"], "call-1");
                assert_eq!(input[2]["name"], "exec");
                assert!(!body.to_string().contains("opaque-account-state"));
            }
        }
    }

    /// Durable opaque state must survive repair without resurrecting a native
    /// function call whose portable counterpart was removed as unanswered.
    #[test]
    fn repaired_native_replay_keeps_reasoning_without_resurrecting_removed_calls() {
        let provider = CodexModelProvider {
            model: "test-model".into(),
            effort: "high".into(),
        };
        let reasoning =
            json!({"type":"reasoning", "encrypted_content":"opaque-test-state", "summary":[]});
        let (message, _) = ResponseState::default().finish(json!({
            "status":"completed", "output":[reasoning.clone(),
                {"type":"function_call", "id":"item-kept", "call_id":"kept", "name":"inspect", "arguments":"{}"},
                {"type":"function_call", "id":"item-removed", "call_id":"removed", "name":"inspect", "arguments":"{}"}]
        })).unwrap();
        let mut restored: ModelMessage =
            serde_json::from_slice(&serde_json::to_vec(&message).unwrap()).unwrap();
        let ModelMessage::Assistant {
            tool_calls,
            provider_state,
            ..
        } = &mut restored
        else {
            unreachable!()
        };
        tool_calls.retain(|call| call.id == "kept");
        let Some(ModelProviderState::OpenAiResponses {
            account_identity, ..
        }) = provider_state
        else {
            unreachable!()
        };
        *account_identity = Some("test-account".into());
        let messages = vec![
            ModelMessage::user("inspect"),
            restored,
            ModelMessage::tool("kept", "ok"),
        ];
        for subscription_only in [false, true] {
            let mut request = ModelTurnRequest {
                fast: false,
                ultrafast: false,
                request_id: None,
                session_id: None,
                prompt_cache_key: None,
                turn_routing: Default::default(),
                messages: messages.clone(),
                tools: vec![],
                output_schema: None,
            };
            let body = provider
                .request_body_for_account(&mut request, "test-account", None, subscription_only)
                .unwrap();
            let input = body["input"].as_array().unwrap();
            assert_eq!(input.len(), 4);
            assert_eq!(input[1], reasoning);
            assert_eq!(input[2]["call_id"], "kept");
            assert_eq!(input[3]["type"], "function_call_output");
            assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        }
    }

    #[tokio::test]
    async fn api_billing_uses_api_credentials_without_subscription_recovery() {
        let mut access = SubscriptionAccess {
            token: "test-api-key".into(),
            account_id: String::new(),
            auth_file: None,
        };
        assert_eq!(access.endpoint(), "https://api.openai.com/v1/responses");
        let identity = access.identity();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut bytes = [0; 1024];
                let size = socket.read(&mut bytes).await.unwrap();
                assert!(size > 0);
                request.extend_from_slice(&bytes[..size]);
            }
            let request = String::from_utf8(request).unwrap().to_lowercase();
            assert!(request.contains("authorization: bearer test-api-key\r\n"));
            assert!(!request.contains("chatgpt-account-id"));
            socket
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let response = access
            .send_with_recovery(
                reqwest::Client::new()
                    .get(endpoint)
                    .timeout(Duration::from_secs(2)),
                &identity,
                async { panic!("API authentication must not fall back to a ChatGPT subscription") },
            )
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn authentication_recovery_retries_once_without_crossing_accounts() {
        tokio::time::timeout(Duration::from_secs(10), async {
            for (statuses, recovery) in [
                (vec![200], "unused"),
                (vec![403], "unused"),
                (vec![401, 200], "same"),
                (vec![401, 401], "same"),
                (vec![401], "changed"),
                (vec![401], "failed"),
            ] {
                const BODY: &str = "synthetic-private-context";
                let expected_status = *statuses.last().unwrap();
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
                let server = tokio::spawn(async move {
                    for (index, status) in statuses.into_iter().enumerate() {
                        let (mut socket, _) = listener.accept().await.unwrap();
                        let mut request = Vec::new();
                        while !request.ends_with(BODY.as_bytes()) {
                            let mut bytes = [0; 1024];
                            let count = socket.read(&mut bytes).await.unwrap();
                            assert!(count > 0);
                            request.extend_from_slice(&bytes[..count]);
                        }
                        let request = String::from_utf8(request).unwrap();
                        let headers = request.split("\r\n\r\n").next().unwrap().to_lowercase();
                        assert!(headers.starts_with("post /responses http/1.1\r\n"));
                        assert!(headers.lines().any(|line| line == "chatgpt-account-id: account-a"));
                        let token = if index == 0 { "old-token" } else { "new-token" };
                        assert!(headers.lines().any(|line| line == format!("authorization: bearer {token}")));
                        assert_eq!(request.split("\r\n\r\n").nth(1), Some(BODY));
                        socket.write_all(format!("HTTP/1.1 {status} Probe\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
                    }
                    listener
                });
                let mut access = SubscriptionAccess { token: "old-token".into(), account_id: "account-a".into(), auth_file: None };
                let account = access.identity();
                let refreshes = std::sync::atomic::AtomicUsize::new(0);
                let result = access.send_with_recovery(
                    reqwest::Client::new().post(endpoint).body(BODY).timeout(Duration::from_secs(1)),
                    &account,
                    async {
                        refreshes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        ensure!(recovery != "failed", "synthetic refresh failure");
                        Ok(SubscriptionAccess {
                            token: "new-token".into(),
                            account_id: if recovery == "changed" { "account-b" } else { "account-a" }.into(),
                            auth_file: None,
                        })
                    },
                ).await;
                assert_eq!(refreshes.load(std::sync::atomic::Ordering::SeqCst), usize::from(recovery != "unused"));
                if matches!(recovery, "changed" | "failed") {
                    assert!(result.is_err());
                    assert_eq!(access.token, "old-token");
                } else {
                    assert_eq!(result.unwrap().status().as_u16(), expected_status);
                }
                assert_eq!(access.identity(), account);
                let listener = server.await.unwrap();
                assert!(tokio::time::timeout(Duration::from_millis(25), listener.accept()).await.is_err(),
                    "no extra retry or changed-account request may reach the endpoint");
            }
        }).await.expect("authentication recovery must remain bounded");
    }

    #[tokio::test]
    async fn turn_state_is_replayed_within_a_turn_and_never_into_the_next() {
        // Failure mode: a turn's requests stop sharing the routing slot, so each
        // looks like a new turn to the backend and is routed afresh.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut sent = Vec::new();
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                    let mut bytes = [0; 1024];
                    let count = socket.read(&mut bytes).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&bytes[..count]);
                }
                let headers = String::from_utf8_lossy(&request).to_lowercase();
                sent.push(headers.lines().find_map(|line| {
                    line.strip_prefix("x-codex-turn-state: ")
                        .map(str::to_string)
                }));
                socket.write_all(b"HTTP/1.1 200 OK\r\nx-codex-turn-state: sticky\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            }
            sent
        });
        let provider = CodexModelProvider {
            model: "test-model".into(),
            effort: "low".into(),
        };
        let mut access = SubscriptionAccess {
            token: "token".into(),
            account_id: "account".into(),
            auth_file: None,
        };
        let account = access.identity();
        let request = || ModelTurnRequest {
            fast: false,
            ultrafast: false,
            request_id: None,
            session_id: None,
            prompt_cache_key: None,
            turn_routing: Default::default(),
            messages: Vec::new(),
            tools: Vec::new(),
            output_schema: None,
        };
        let turn = request();
        for request in [&turn, &turn.clone(), &request()] {
            provider
                .send(
                    &reqwest::Client::new(),
                    &endpoint,
                    &mut access,
                    &account,
                    request,
                    &json!({}),
                )
                .await
                .unwrap();
        }
        assert_eq!(
            server.await.unwrap(),
            [None, Some("sticky".to_string()), None]
        );
    }

    #[tokio::test]
    async fn quota_rejection_reports_retry_delay_without_generation_or_private_details() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                let mut bytes = [0; 1024];
                let count = socket.read(&mut bytes).await.unwrap();
                assert!(count > 0);
                request.extend_from_slice(&bytes[..count]);
            }
            socket.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 12\r\nConnection: close\r\n\r\n{\"error\":{\"type\":\"usage_limit_reached\",\"message\":\"private-token private-account\",\"resets_in_seconds\":99}}").await.unwrap();
        });
        let response = reqwest::Client::new().get(endpoint).send().await.unwrap();
        let (progress, mut events) = mpsc::unbounded_channel();
        let provider = CodexModelProvider {
            model: "test-model".into(),
            effort: "low".into(),
        };
        let error = provider
            .read_stream(response, Some(&progress), Some("test-request"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("limit reached") && error.contains("12 seconds"));
        assert!(!error.contains("private-") && !error.contains("99 seconds"));
        assert!(events.try_recv().is_err());
        server.await.unwrap();
    }

    #[test]
    fn reasoning_items_publish_lifecycle_and_completed_only_summaries() {
        let mut state = ResponseState::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        for (event_type, summary) in [
            ("response.output_item.added", json!([])),
            (
                "response.output_item.done",
                json!([{"type":"summary_text", "text":"Checking replay"}]),
            ),
        ] {
            state
                .event(
                    &json!({"type":event_type,"output_index":0,
                "item":{"type":"reasoning","id":"reason","summary":summary}}),
                    Some(&tx),
                    "model",
                    "medium",
                )
                .unwrap();
        }
        state
            .event(
                &json!({"type":"response.completed", "response":{"output":[
                    {"type":"reasoning", "id":"reason", "summary":[
                        {"type":"summary_text", "text":"Checking replay safely"}
                    ]}
                ]}}),
                Some(&tx),
                "model",
                "medium",
            )
            .unwrap();
        let mut events = Vec::new();
        while let Ok(ProviderProgress::ProviderEvent {
            kind,
            content_text,
            payload,
            ..
        }) = rx.try_recv()
        {
            if kind == "reasoning_snapshot" {
                assert_eq!(
                    payload,
                    json!({"reasoning_id":"reason", "text":"Checking replay safely", "complete":true})
                );
            }
            events.push((kind, content_text));
        }
        assert_eq!(
            events,
            vec![
                ("item/started:reasoning".into(), None),
                ("reasoning_delta".into(), Some("Checking replay".into())),
                ("item/completed:reasoning".into(), None),
                ("reasoning_snapshot".into(), None),
            ]
        );
        assert_eq!(
            state.output[&0]["summary"][0]["text"],
            "Checking replay safely"
        );
        assert_eq!(state.reasoning, "Checking replay safely");
    }

    #[test]
    fn reasoning_summary_boundaries_preserve_streamed_fragments() {
        let mut state = ResponseState::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        for (item, part, text) in [
            ("first", 0, "Running "),
            ("first", 0, "validation"),
            ("first", 1, "Reviewing the diff"),
            ("second", 0, "Checking replay"),
        ] {
            state
                .event(
                    &json!({"type":"response.reasoning_summary_text.delta",
                "item_id":item,"summary_index":part,"delta":text}),
                    Some(&tx),
                    "model",
                    "low",
                )
                .unwrap();
        }
        for (item, part, text) in [
            ("first", 0, "Running validation"),
            ("second", 0, "Checking replay safely"),
            ("third", 0, "Completed-only summary"),
            ("third", 0, "Completed-only summary"),
        ] {
            state
                .event(
                    &json!({"type":"response.reasoning_summary_text.done",
                        "item_id":item,"summary_index":part,"text":text}),
                    Some(&tx),
                    "model",
                    "low",
                )
                .unwrap();
        }
        for event in [
            json!({"type":"response.reasoning_summary_part.done",
                "item_id":"fourth", "summary_index":0,
                "part":{"type":"summary_text", "text":"Atomic summary"}}),
            json!({"type":"response.reasoning_summary_text.done",
                "item_id":"fourth", "summary_index":0, "text":"Atomic summary"}),
            json!({"type":"response.completed", "response":{"status":"completed", "output":[
                {"type":"reasoning", "id":"fifth", "summary":[
                    {"type":"summary_text", "text":"Final-only summary"}]}]}}),
        ] {
            state.event(&event, Some(&tx), "model", "low").unwrap();
        }
        let expected = "Running validation\n\nReviewing the diff\n\nChecking replay safely\n\nCompleted-only summary\n\nAtomic summary\n\nFinal-only summary";
        assert_eq!(state.reasoning, expected);
        let mut streamed = String::new();
        while let Ok(event) = rx.try_recv() {
            if let ProviderProgress::ProviderEvent {
                content_text: Some(text),
                ..
            } = event
            {
                streamed.push_str(&text);
            }
        }
        assert_eq!(streamed, expected);
    }

    #[test]
    fn streamed_limits_abort_partial_calls_and_expose_only_structured_reset_details() {
        let (progress, mut events) = mpsc::unbounded_channel();
        let mut state = ResponseState::default();
        for event in [
            json!({"type":"response.output_item.added","item":{"type":"function_call","id":"item","call_id":"call","name":"","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"item","delta":"{"}),
        ] {
            assert!(
                state
                    .event(&event, Some(&progress), "test-model", "low")
                    .unwrap()
                    .is_none()
            );
        }
        assert!(matches!(
            events.try_recv().unwrap(),
            ProviderProgress::ToolCallGenerating { .. }
        ));
        let failure = json!({"type":"response.failed","response":{"error":{
            "code":"rate_limit_exceeded", "message":"private-account private-token", "resets_at":1893456000
        }}});
        let error = state
            .event(&failure, Some(&progress), "test-model", "low")
            .unwrap_err()
            .to_string();
        assert!(error.contains("limit reached") && error.contains("2030-01-01 00:00:00 UTC"));
        assert!(!error.contains("private-"));
        assert!(matches!(
            events.try_recv().unwrap(),
            ProviderProgress::ToolCallInputDelta { .. }
        ));
        assert!(matches!(
            events.try_recv().unwrap(),
            ProviderProgress::ProviderEvent { kind, payload, raw_payload, .. }
                if kind == "native_model_terminal_failure"
                    && payload == json!({
                        "event_type":"response.failed",
                        "code":"rate_limit_exceeded",
                        "retryable":false,
                    })
                    && raw_payload.is_none()
        ));
        assert!(events.try_recv().is_err());
        for kind in [
            "invalid_value",
            "rate_limit_exceeded",
            "server_error",
            "cyber_policy",
        ] {
            let error = state
                .event(
                    &json!({"type":"response.failed","response":{"error":{"type":kind}}}),
                    None,
                    "test-model",
                    "low",
                )
                .unwrap_err();
            let failure = error.downcast_ref::<TerminalResponseFailure>().unwrap();
            assert_eq!(failure.retryable, kind == "server_error");
            assert!(failure.message.contains(&format!("code={kind}")));
            if kind == "cyber_policy" {
                assert!(
                    failure
                        .message
                        .contains("blocked by OpenAI’s cybersecurity policy")
                );
                assert!(
                    !failure
                        .message
                        .contains("Provider terminal failure is retryable")
                );
            }
        }
        let context_error = subscription_failure_message(
            Some(&json!({"code":"context_length_exceeded"})),
            None,
            None,
        );
        assert!(context_error.contains("compact the conversation"));
        let malformed = subscription_failure_message(
            Some(&json!({"code":"private-token", "message":"private-account"})),
            None,
            Some("private-header"),
        );
        assert!(!malformed.contains("private-"));
        let rejected_effort = subscription_failure_message(
            Some(
                &json!({"code":"invalid_value", "param":"reasoning.effort", "message":"private-account"}),
            ),
            Some(reqwest::StatusCode::BAD_REQUEST),
            None,
        );
        assert!(rejected_effort.contains("code=invalid_value, param=reasoning.effort"));
        assert!(!rejected_effort.contains("private-account"));
        let dated = subscription_failure_message(
            Some(&json!({"resets_in_seconds":99})),
            Some(reqwest::StatusCode::TOO_MANY_REQUESTS),
            Some("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        assert!(dated.contains("2015-10-21 07:28:00 UTC") && !dated.contains("99 seconds"));
    }

    #[test]
    fn native_tool_input_progress_starts_at_call_announcement_and_ignores_empty_deltas() {
        let (progress, mut events) = mpsc::unbounded_channel();
        let mut state = ResponseState::default();
        for event in [
            json!({"type":"response.output_item.added","item":{"type":"function_call","id":"item","call_id":"call","name":"","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"item","delta":""}),
            json!({"type":"response.function_call_arguments.delta","item_id":"item","delta":"{"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"item","delta":"\"path\":"}),
        ] {
            state
                .event(&event, Some(&progress), "test-model", "low")
                .unwrap();
        }
        assert!(matches!(
            events.try_recv(),
            Ok(ProviderProgress::ToolCallGenerating { id: Some(id) }) if id == "call"
        ));
        assert!(matches!(
            events.try_recv(),
            Ok(ProviderProgress::ToolCallInputDelta { id: Some(id) }) if id == "call"
        ));
        assert!(matches!(
            events.try_recv(),
            Ok(ProviderProgress::ToolCallInputDelta { id: Some(id) }) if id == "call"
        ));
        assert!(events.try_recv().is_err());
        state.event(
            &json!({"type":"response.function_call_arguments.delta","item_id":"item","delta":"\"file\",\"action\":\"edit\",\"body\":\""}),
            Some(&progress), "test-model", "low",
        ).unwrap();
        assert!(matches!(
            events.try_recv(),
            Ok(ProviderProgress::ToolCallInputDelta { .. })
        ));
        assert!(
            matches!(events.try_recv(), Ok(ProviderProgress::ToolCallAction { id: Some(id), action })
            if id == "call" && action == "edit")
        );
        state.event(
            &json!({"type":"response.output_item.added","item":{"type":"function_call","id":"next","call_id":"next-call","name":"","arguments":"{\"action\":\"read\","}}),
            Some(&progress), "test-model", "low",
        ).unwrap();
        assert!(matches!(
            events.try_recv(),
            Ok(ProviderProgress::ToolCallGenerating { .. })
        ));
        assert!(
            matches!(events.try_recv(), Ok(ProviderProgress::ToolCallAction { id: Some(id), action })
            if id == "next-call" && action == "read")
        );
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn catalog_version_discovery_accepts_stable_metadata_and_rejects_invalid_responses() {
        for (body, expected) in [
            (
                json!({"name":"@openai/codex","version":"0.160.0"}).to_string(),
                Some("0.160.0"),
            ),
            (
                json!({"name":"other-package","version":"0.160.0"}).to_string(),
                None,
            ),
            (
                json!({"name":"@openai/codex","version":"0.160.0-beta.1"}).to_string(),
                None,
            ),
            (
                json!({"name":"@openai/codex","version":"0.0160.0"}).to_string(),
                None,
            ),
            (
                json!({"name":"@openai/codex","version":"+0.160.0"}).to_string(),
                None,
            ),
            ("x".repeat(64 * 1024 + 1), None),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/latest", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let mut chunk = [0; 1024];
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&chunk[..n]);
                }
                assert!(
                    !String::from_utf8_lossy(&request)
                        .to_ascii_lowercase()
                        .contains("authorization:")
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                // Oversized bodies may be refused before the write completes.
                let _ = socket.write_all(response.as_bytes()).await;
            });
            let result = fetch_catalog_client_version(&reqwest::Client::new(), &endpoint).await;
            assert_eq!(result.ok().as_deref(), expected);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn disconnected_stream_retains_transport_cause_without_request_url() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "http://{}/private-request-detail",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 1000\r\nConnection: close\r\n\r\ndata: ").await.unwrap();
        });
        let response = reqwest::Client::new().get(endpoint).send().await.unwrap();
        let provider = CodexModelProvider {
            model: "test-model".into(),
            effort: "xhigh".into(),
        };
        let error = provider
            .read_stream(response, None, None)
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.starts_with("Codex model stream disconnected: "));
        assert!(!message.contains("private-request-detail"));
        assert!(
            error
                .chain()
                .any(|cause| cause.downcast_ref::<reqwest::Error>().is_some())
        );
        assert_eq!(
            crate::provider::classify_provider_error(&error),
            crate::provider::ProviderErrorKind::ConnectionLost
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn terminal_retries_discard_partial_tools_and_stop_on_permanent_failures() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (code, top_level) in [
            ("server_error", false),
            ("server_error", true),
            ("new_backend_error", false),
            ("new_backend_error", true),
            ("invalid_value", false),
            ("invalid_value", true),
            ("cyber_policy", false),
            ("cyber_policy", true),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
            let retry = matches!(code, "server_error" | "new_backend_error");
            let server = tokio::spawn(async move {
                let mut previous = None;
                for attempt in 0..if retry { 2 } else { 1 } {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut bytes = Vec::new();
                    let end = loop {
                        let mut chunk = [0; 4096];
                        let n = socket.read(&mut chunk).await.unwrap();
                        assert!(n > 0);
                        bytes.extend_from_slice(&chunk[..n]);
                        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                            break end + 4;
                        }
                    };
                    let headers = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
                    assert!(headers.contains("chatgpt-account-id: retry-account"));
                    let len = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .trim()
                        .parse::<usize>()
                        .unwrap();
                    while bytes.len() < end + len {
                        let mut chunk = [0; 4096];
                        let n = socket.read(&mut chunk).await.unwrap();
                        assert!(n > 0);
                        bytes.extend_from_slice(&chunk[..n]);
                    }
                    let body: Value = serde_json::from_slice(&bytes[end..end + len]).unwrap();
                    if let Some(previous) = previous.as_ref() {
                        assert_eq!(&body, previous);
                    }
                    previous = Some(body);
                    let events = if attempt == 0 {
                        vec![
                            json!({"type":"response.output_item.added", "item":{
                            "type":"function_call", "id":"discard-item", "call_id":"discard-call",
                            "name":"inspect", "arguments":"{}"}}),
                            if top_level {
                                json!({"type":"error", "code":code, "param":"model",
                                    "message":"private-token private-account"})
                            } else {
                                json!({"type":"response.failed", "response":{"error":{
                                    "code":code, "message":"private-token private-account"}}})
                            },
                        ]
                    } else {
                        vec![
                            json!({"type":"response.completed", "response":{"status":"completed", "output":[{
                            "type":"function_call", "call_id":"final-call", "name":"inspect", "arguments":"{}"}]}}),
                        ]
                    };
                    let frames = events
                        .iter()
                        .map(|event| format!("data: {event}\n\n"))
                        .collect::<String>();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        frames.len(),
                        frames
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                }
            });
            let mut access = SubscriptionAccess {
                token: "test-token".into(),
                account_id: "retry-account".into(),
                auth_file: None,
            };
            let account = access.identity();
            let provider = CodexModelProvider {
                model: "test-model".into(),
                effort: "low".into(),
            };
            let request = ModelTurnRequest {
                request_id: Some("same-request".into()),
                session_id: None,
                prompt_cache_key: Some("same-cache".into()),
                turn_routing: Default::default(),
                messages: vec![],
                tools: vec![],
                fast: false,
                ultrafast: false,
                output_schema: None,
            };
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                provider.send_with_terminal_retries(
                    &reqwest::Client::new(),
                    &mut access,
                    &account,
                    &request,
                    (
                        &endpoint,
                        &json!({"model":"test-model", "prompt_cache_key":"same-cache"}),
                    ),
                    Some(&tx),
                ),
            )
            .await
            .unwrap();
            if retry {
                let (message, _) = result.unwrap();
                match message {
                    ModelMessage::Assistant { tool_calls, .. } => {
                        assert_eq!(tool_calls.len(), 1);
                        assert_eq!(tool_calls[0].id, "final-call");
                    }
                    _ => panic!("expected assistant tools"),
                }
            } else {
                let error = result.unwrap_err();
                assert!(
                    !error
                        .downcast_ref::<TerminalResponseFailure>()
                        .unwrap()
                        .retryable
                );
                assert!(!error.to_string().contains("private-"));
            }
            let mut header_events = 0;
            while let Ok(event) = rx.try_recv() {
                assert!(!format!("{event:?}").contains("private-"));
                if let ProviderProgress::ProviderEvent { kind, payload, .. } = event
                    && kind == "native_model_transport"
                    && payload["phase"] == "response_headers"
                {
                    header_events += 1;
                    assert_eq!(payload["attempt"], header_events);
                    assert_eq!(payload["request_id"], "same-request");
                    assert_eq!(payload["status"], 200);
                    assert!(payload["send_ms"].is_u64());
                }
            }
            assert_eq!(header_events, if retry { 2 } else { 1 });
            server.await.unwrap();
        }
    }

    #[test]
    fn public_api_uses_context_window_not_maximum_output() {
        for model in [
            "gpt-6.2-astra",
            "gpt-6.2-sol",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
            "gpt-6-sol",
            "gpt-6-astra",
        ] {
            assert_eq!(api_context_window(model), Some(1_050_000));
        }
        assert_eq!(api_context_window("gpt-6.1-sol-unverified"), None);
    }

    #[test]
    fn speed_modes_use_catalog_capabilities_and_explicit_tier_routing() {
        let provider = CodexModelProvider {
            model: "test-model".into(),
            effort: "low".into(),
        };
        let mut request = ModelTurnRequest {
            fast: false,
            ultrafast: false,
            request_id: None,
            session_id: None,
            prompt_cache_key: None,
            turn_routing: Default::default(),
            messages: vec![ModelMessage::user("test")],
            tools: Vec::new(),
            output_schema: None,
        };
        assert!(
            provider
                .request_body(&request)
                .unwrap()
                .get("service_tier")
                .is_none()
        );
        request.fast = true;
        assert!(
            provider
                .request_body_for_account(&mut request, "api-account", None, false)
                .unwrap_err()
                .to_string()
                .contains("API-key billing is not allowed")
        );
        assert_eq!(
            provider
                .request_body_for_account(&mut request, "subscription-account", None, true)
                .unwrap()["service_tier"],
            "priority"
        );
        request.fast = false;
        request.ultrafast = true;
        assert_eq!(
            provider.request_body(&request).unwrap()["service_tier"],
            "ultrafast"
        );
        request.fast = true;
        assert!(
            provider
                .request_body(&request)
                .unwrap_err()
                .to_string()
                .contains("either fast or ultrafast")
        );
        for (tiers, legacy, expected) in [
            (json!([]), json!([]), false),
            (json!([{"id":"flex"}]), json!([]), false),
            (json!([{"id":"priority"}]), json!([]), true),
            (json!([]), json!(["fast"]), true),
        ] {
            let capabilities: ModelCapabilities = serde_json::from_value(json!({
                "slug":"test-model", "supported_reasoning_levels":[{"effort":"low"}],
                "service_tiers":tiers, "additional_speed_tiers":legacy
            }))
            .unwrap();
            assert_eq!(capabilities.supports_fast(), expected);
            assert!(!capabilities.supports_ultrafast());
        }
        for (tiers, legacy) in [
            (json!([{"id":"ultrafast"}]), json!([])),
            (json!([]), json!(["ultrafast"])),
        ] {
            let capabilities: ModelCapabilities = serde_json::from_value(json!({
                "slug":"test-model", "supported_reasoning_levels":[],
                "service_tiers":tiers, "additional_speed_tiers":legacy
            }))
            .unwrap();
            assert!(capabilities.supports_ultrafast());
            assert!(!capabilities.supports_fast());
        }
    }

    #[test]
    fn catalog_ultra_uses_the_highest_accepted_responses_effort() {
        let request = ModelTurnRequest {
            fast: false,
            ultrafast: false,
            request_id: None,
            session_id: None,
            prompt_cache_key: None,
            turn_routing: Default::default(),
            messages: vec![ModelMessage::user("test")],
            tools: Vec::new(),
            output_schema: None,
        };
        let provider = CodexModelProvider {
            model: "gpt-6.1-sol".into(),
            effort: "ultra".into(),
        };
        let body = provider.request_body(&request).unwrap();
        assert_eq!(body["model"], "gpt-6.1-sol");
        assert_eq!(body["reasoning"]["effort"], "max");
        assert_eq!(body["reasoning"]["summary"], "detailed");
    }

    #[test]
    fn catalog_context_limits_preserve_provider_headroom_without_overflow() {
        let mut metadata = json!({
            "slug": "test-model", "supported_reasoning_levels": [{"effort": "low"}],
            "context_window": 200_000, "max_context_window": 400_000
        });
        let usable = |metadata: &Value| {
            serde_json::from_value::<ModelCapabilities>(metadata.clone())?.usable_context_window()
        };
        assert_eq!(usable(&metadata).unwrap(), 190_000);
        metadata["effective_context_window_percent"] = json!(80);
        assert_eq!(usable(&metadata).unwrap(), 160_000);
        metadata["context_window"] = Value::Null;
        assert_eq!(usable(&metadata).unwrap(), 320_000);
        metadata["max_context_window"] = json!(u64::MAX);
        metadata["effective_context_window_percent"] = json!(100);
        assert_eq!(usable(&metadata).unwrap(), u64::MAX);
        for percent in [0, 101] {
            metadata["effective_context_window_percent"] = json!(percent);
            assert!(usable(&metadata).is_err());
        }
        metadata["effective_context_window_percent"] = json!(95);
        for window in [Value::Null, json!(0), json!(-1)] {
            metadata["max_context_window"] = window;
            assert!(usable(&metadata).is_err());
        }
    }

    #[tokio::test]
    async fn account_mismatch_is_rejected_before_connecting() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
        let provider = CodexModelProvider {
            model: "gpt-6-astra".into(),
            effort: "low".into(),
        };
        let original = SubscriptionAccess {
            token: "old-token".into(),
            account_id: "account-a".into(),
            auth_file: None,
        };
        let mut changed = SubscriptionAccess {
            token: "new-token".into(),
            account_id: "account-b".into(),
            auth_file: None,
        };
        let refreshed = SubscriptionAccess {
            token: "refreshed-token".into(),
            account_id: "account-a".into(),
            auth_file: None,
        };
        assert_eq!(original.identity(), refreshed.identity());
        let request = ModelTurnRequest {
            fast: false,
            ultrafast: false,
            request_id: None,
            session_id: Some("session".into()),
            prompt_cache_key: None,
            turn_routing: Default::default(),
            messages: vec![ModelMessage::user("private context")],
            tools: Vec::new(),
            output_schema: None,
        };
        let error = provider
            .send(
                &reqwest::Client::new(),
                &endpoint,
                &mut changed,
                &original.identity(),
                &request,
                &provider.request_body(&request).unwrap(),
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("credentials changed during this turn")
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(25), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn call_announcement_precedes_arguments_and_native_output_survives_replay() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
            let (first_tx, first_rx) = oneshot::channel();
            let (finish_tx, finish_rx) = oneshot::channel();
            let native_output = json!([
                {"type":"reasoning","id":"reason","encrypted_content":"opaque","summary":[]},
                {"type":"message","id":"comment","role":"assistant","phase":"commentary",
                    "content":[{"type":"output_text","text":"Checking."}]},
                {"type":"function_call","id":"item","call_id":"call","name":"inspect",
                    "arguments":"{\"action\":\"inspect\"}"}
            ]);
            let expected_output = native_output.clone();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let (end, len) = loop {
                    let mut bytes = [0; 4096];
                    let n = socket.read(&mut bytes).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&bytes[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]).to_lowercase();
                        assert!(headers.contains("authorization: bearer test-token"));
                        assert!(headers.contains("chatgpt-account-id: test-account"));
                        // Wire names are strings the compiler cannot check,
                        // and the cost of getting this one wrong is silent:
                        // the turn still succeeds, it just may not be routed
                        // to the cache its prefix lives in. `session-id`
                        // carries the prompt cache key, per upstream; the
                        // session's own identity rides `thread-id`.
                        assert!(headers.contains("session-id: cache"));
                        assert!(headers.contains("thread-id: session"));
                        assert!(headers.contains("x-openai-internal-codex-responses-lite: true"));
                        assert!(headers.contains("x-codex-routing-hint: model=gpt-6-astra;tier=priority"));
                        let len: usize = headers.lines().find_map(|line| line.strip_prefix("content-length: ")).unwrap().parse().unwrap();
                        break (end + 4, len);
                    }
                };
                while request.len() < end + len {
                    let mut bytes = [0; 4096];
                    let n = socket.read(&mut bytes).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&bytes[..n]);
                }
                let body: Value = serde_json::from_slice(&request[end..end + len]).unwrap();
                assert_eq!(body["reasoning"]["summary"], "detailed");
                assert_eq!(body["store"], false);
                assert_eq!(body["service_tier"], "priority");
                assert_eq!(body["prompt_cache_key"], "cache");
                assert!(body.get("tools").is_none());
                assert_eq!(body["input"][0]["type"], "additional_tools");
                assert_eq!(body["input"][0]["tools"][0]["name"], "inspect");
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await.unwrap();
                // An explicit call announcement is generation, even before its first argument.
                for event in [
                    json!({"type":"response.output_item.added","item":{"type":"function_call","id":"item","call_id":"call","name":"","arguments":""}}),
                    json!({"type":"response.function_call_arguments.delta","item_id":"item","delta":""}),
                    json!({"type":"response.reasoning_summary_text.delta","delta":"Thinking"})
                ] {
                    socket.write_all(format!("data: {event}\r\n\r\n").as_bytes()).await.unwrap();
                }
                first_rx.await.unwrap();
                let first = json!({"type":"response.function_call_arguments.delta","item_id":"item","delta":"{"});
                socket.write_all(format!("data: {first}\n\n").as_bytes()).await.unwrap();
                finish_rx.await.unwrap();
                for (index, item) in native_output.as_array().unwrap().iter().enumerate() {
                    let event = json!({"type":"response.output_item.done","output_index":index,"item":item});
                    socket.write_all(format!("data: {event}\n\n").as_bytes()).await.unwrap();
                }
                let end = json!({"type":"response.completed","response":{"status":"completed","output":[],
                    "usage":{"input_tokens":12,"output_tokens":3,"input_tokens_details":{"cached_tokens":4,"cache_write_tokens":2},"output_tokens_details":{"reasoning_tokens":2}}}});
                // Split the SSE frame across transport chunks as well.
                let frame = format!("data: {end}\n\n");
                socket.write_all(&frame.as_bytes()[..7]).await.unwrap();
                socket.write_all(&frame.as_bytes()[7..]).await.unwrap();
            });
            let provider = CodexModelProvider { model: "gpt-6-astra".into(), effort: "low".into() };
            let mut request = ModelTurnRequest { fast: true, ultrafast: false, request_id: Some("request".into()), session_id: Some("session".into()),
                prompt_cache_key: Some("cache".into()),
                turn_routing: Default::default(), messages: vec![ModelMessage::user("Inspect.")],
                tools: vec![super::super::ModelToolDefinition::new("inspect", "Inspect", json!({"type":"object"})).unwrap()], output_schema: None };
            let mut access = SubscriptionAccess { token: "test-token".into(), account_id: "test-account".into(), auth_file: None };
            let account = access.identity();
            let capabilities = serde_json::from_value(json!({
                "slug":"gpt-6-astra", "supported_reasoning_levels":[],
                "use_responses_lite":true, "default_reasoning_summary":"none"
            })).unwrap();
            let body = provider.request_body_with_capabilities(&request, Some(&capabilities), true).unwrap();
            assert_eq!(body["parallel_tool_calls"], false);
            assert_eq!(body["reasoning"]["summary"], "detailed");
            let response = provider.send(&reqwest::Client::new(), &endpoint,
                &mut access, &account,
                &request, &body).await.unwrap();
            let (tx, mut rx) = mpsc::unbounded_channel();
            let read = tokio::spawn(async move { provider.read_stream(response, Some(&tx), Some("test-request")).await });
            for phase in ["first_body_chunk", "first_sse_event"] {
                assert!(matches!(rx.recv().await.unwrap(), ProviderProgress::ProviderEvent { kind, payload, .. }
                    if kind == "native_model_transport" && payload["phase"] == phase
                        && payload["request_id"] == "test-request" && payload["read_ms"].is_u64()));
            }
            assert!(matches!(rx.recv().await.unwrap(), ProviderProgress::ToolCallGenerating { id: Some(id) } if id == "call"));
            assert!(matches!(rx.recv().await.unwrap(), ProviderProgress::ProviderEvent { kind, .. } if kind == "reasoning_delta"));
            assert!(rx.try_recv().is_err());
            assert!(!read.is_finished(), "generation must be visible before any argument arrives");
            first_tx.send(()).unwrap();
            assert!(matches!(rx.recv().await.unwrap(), ProviderProgress::ToolCallInputDelta { id: Some(id) } if id == "call"));
            assert!(!read.is_finished(), "complete arguments must still be withheld");
            finish_tx.send(()).unwrap();
            let (message, raw) = read.await.unwrap().unwrap();
            server.await.unwrap();
            let usage = response_usage(&raw);
            assert_eq!((usage.input_tokens, usage.cached_input_tokens, usage.cache_creation_input_tokens, usage.output_tokens, usage.total_tokens), (6, 4, 2, 3, 15));
            let audit = std::iter::from_fn(|| rx.try_recv().ok()).find_map(|event| match event {
                ProviderProgress::ProviderEvent { kind, payload, .. } if kind == "native_model_usage" => Some(payload),
                _ => None,
            }).expect("per-request usage survives the SSE decoder");
            assert_eq!(audit["request_id"], "test-request");
            assert_eq!(audit["complete"], true);
            assert_eq!(audit["usage"], raw["usage"]);
            // Simulate Borg's durable serialization before the next tool round.
            request.messages.push(serde_json::from_value(serde_json::to_value(&message).unwrap()).unwrap());
            request.messages.push(ModelMessage::Tool { tool_call_id: "call".into(), content: "ok".into(), attachments: Vec::new() });
            let provider = CodexModelProvider { model: "gpt-6-astra".into(), effort: "low".into() };
            let replay = provider.request_body(&request).unwrap();
            assert_eq!(&replay["input"].as_array().unwrap()[1..4], expected_output.as_array().unwrap());
            assert_eq!(replay["input"][4], json!({"type":"function_call_output","call_id":"call","output":"ok"}));
            assert_eq!(replay["prompt_cache_key"], "cache");
        }).await.expect("stream test timed out");
    }

    #[test]
    fn incomplete_or_duplicate_calls_never_become_executable_results() {
        let call =
            json!({"type":"function_call","call_id":"call","name":"inspect","arguments":"{}"});
        let mut partial = call.clone();
        partial["arguments"] = json!("{");
        for response in [
            json!({"status":"incomplete","output":[call.clone()]}),
            json!({"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[call.clone()]}),
            json!({"status":"completed","output":[call.clone(),call.clone()]}),
            json!({"status":"completed","output":[partial.clone()]}),
            json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[partial]}),
        ] {
            assert!(ResponseState::default().finish(response).is_err());
        }
    }

    #[test]
    fn a_tool_result_stays_text_and_its_image_travels_separately() {
        let (plain, images) = function_call_output("call-1", "ok", &[]).unwrap();
        assert_eq!(plain["output"], "ok");
        assert!(images.is_none(), "no image, no follow-up message");
        let mut png = Vec::new();
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);
        let image = borg_core::ModelInputAttachment {
            media_type: "image/png".to_string(),
            data_base64: encoded.clone(),
            filename: None,
        };
        let (rich, images) =
            function_call_output("call-1", "screenshot taken", std::slice::from_ref(&image))
                .unwrap();
        assert_eq!(rich["call_id"], "call-1");
        assert!(
            rich["output"].is_string(),
            "a tool result is a string, never content parts: {rich}"
        );
        assert_eq!(rich["output"], "screenshot taken");
        let blocks = images.expect("the image still reaches the model");
        assert_eq!(blocks[0]["type"], "input_image");
        assert_eq!(
            blocks[0]["image_url"],
            format!("data:image/png;base64,{encoded}")
        );
        let mut not_image = image;
        not_image.media_type = "application/pdf".to_string();
        assert!(function_call_output("call-1", "x", &[not_image]).is_err());
    }

    #[test]
    fn corrupt_historical_images_are_not_sent_to_the_api() {
        // This PNG has valid chunks and CRCs, but its IDAT omits the required
        // scanline filter byte. Header-only checks accept it; pixel decoding
        // and the Responses API reject it with invalid_value on input.
        let invalid = borg_core::ModelInputAttachment {
            media_type: "image/png".into(),
            data_base64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAAC0lEQVR4nPvPwAAAAwABAIPJ7GsAAAAASUVORK5CYII=".into(),
            filename: None,
        };
        let provider = CodexModelProvider {
            model: "test-model".into(),
            effort: "low".into(),
        };
        let request = ModelTurnRequest {
            fast: false,
            ultrafast: false,
            request_id: None,
            session_id: None,
            prompt_cache_key: None,
            turn_routing: Default::default(),
            messages: vec![
                ModelMessage::user_with_attachments("look", vec![invalid.clone()]),
                ModelMessage::Tool {
                    tool_call_id: "call-1".into(),
                    content: "screenshot taken".into(),
                    attachments: vec![invalid],
                },
            ],
            tools: vec![],
            output_schema: None,
        };
        let body = provider.request_body(&request).unwrap();
        assert_eq!(body["input"].as_array().unwrap().len(), 2);
        assert!(
            body["input"][0]["content"][1]["text"]
                .as_str()
                .unwrap()
                .contains("could not be decoded")
        );
        assert!(
            body["input"][1]["output"]
                .as_str()
                .unwrap()
                .contains("could not be decoded")
        );
        assert!(!body.to_string().contains("input_image"));
    }

    #[test]
    fn output_limit_truncation_keeps_the_partial_text_as_a_length_finish() {
        let response = json!({
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "half of the"}]}],
        });
        assert!(response_hit_output_limit(&response));
        let (message, raw) = ResponseState::default()
            .finish(response)
            .expect("a max_output_tokens response keeps its text");
        assert!(
            matches!(message, ModelMessage::Assistant { content: Some(text), .. } if text == "half of the")
        );
        assert!(response_hit_output_limit(&raw));
        assert!(!response_hit_output_limit(&json!({"status": "completed"})));
    }

    #[test]
    fn completed_empty_message_with_replayable_reasoning_requests_continuation() {
        let mut state = ResponseState::default();
        let expected = [
            json!({"type":"reasoning","id":"reason","encrypted_content":"opaque","summary":[]}),
            json!({"type":"message","content":[]}),
        ];
        for (index, item) in expected.iter().enumerate() {
            state
                .event(
                    &json!({"type":"response.output_item.done","output_index":index,"item":item}),
                    None,
                    "model",
                    "high",
                )
                .unwrap();
        }
        let (message, raw) = state
            .finish(json!({"status":"completed","output":[],
            "usage":{"input_tokens":120134,"output_tokens":86}}))
            .unwrap();
        assert!(response_completed_without_answer(&raw));
        assert_eq!(response_usage(&raw).output_tokens, 86);
        let (_, completed) = ResponseState::default()
            .finish(json!({"status":"completed","output":expected}))
            .unwrap();
        assert!(response_completed_without_answer(&completed));
        let ModelMessage::Assistant {
            content,
            tool_calls,
            provider_state,
            ..
        } = message
        else {
            panic!("expected an assistant message");
        };
        assert!(content.is_none() && tool_calls.is_empty());
        assert!(
            matches!(provider_state, Some(ModelProviderState::OpenAiResponses { output, .. })
            if output == expected.to_vec())
        );

        // Keep truly empty completions as errors, not continuation loops.
        for output in [
            json!([]),
            json!([{"type":"reasoning"},{"type":"message","content":[]}]),
            json!([{"type":"reasoning","encrypted_content":"opaque"}]),
        ] {
            assert!(
                ResponseState::default()
                    .finish(json!({"status":"completed","output":output}))
                    .is_err()
            );
        }
        let refusal = json!({"status":"completed","output":[
            {"type":"reasoning","encrypted_content":"opaque"},
            {"type":"message","content":[{"type":"refusal","refusal":"no"}]}
        ]});
        assert!(!response_completed_without_answer(&refusal));
        assert!(ResponseState::default().finish(refusal).is_ok());
    }

    #[test]
    fn completed_empty_message_remains_a_terminal_reply_for_the_borg_loop() {
        for content in [json!([]), json!([{"type":"output_text","text":""}])] {
            let (message, raw) = ResponseState::default()
                .finish(json!({
                    "status":"completed",
                    "output":[{"type":"message","role":"assistant","content":content}],
                    "usage":{"input_tokens":8,"output_tokens":4}
                }))
                .expect("the loop decides whether a notification needs a reply");
            assert!(
                matches!(message, ModelMessage::Assistant { content: None, tool_calls, .. }
                if tool_calls.is_empty())
            );
            assert!(!response_completed_without_answer(&raw));
            assert!(!response_hit_output_limit(&raw));
            assert_eq!(response_usage(&raw).output_tokens, 4);
        }
        for item in [
            json!({"type":"message"}),
            json!({"type":"message","content":[{"type":"output_text"}]}),
        ] {
            assert!(
                ResponseState::default()
                    .finish(json!({"status":"completed","output":[item]}))
                    .is_err()
            );
        }
    }

    /// A `max_output_tokens` cut that lands before any text or tool call is
    /// emitted used its whole budget on reasoning. It must stay a continuable
    /// length stop, or the harness never reaches its continuation path and the
    /// turn dies with "Codex returned no answer or tool calls".
    #[test]
    fn output_limit_during_reasoning_stays_a_continuable_length_finish() {
        let response = json!({
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [{"type":"reasoning","id":"reason","encrypted_content":"opaque","summary":[]}],
        });
        let (message, raw) = ResponseState::default()
            .finish(response)
            .expect("a reasoning-only length stop stays continuable");
        let ModelMessage::Assistant {
            content,
            tool_calls,
            provider_state,
            ..
        } = message
        else {
            panic!("expected an assistant message");
        };
        assert!(content.is_none());
        assert!(tool_calls.is_empty());
        assert!(response_hit_output_limit(&raw));
        // The encrypted reasoning has to survive so the continuation resumes
        // from it instead of re-deriving the whole chain.
        assert!(matches!(
            provider_state,
            Some(ModelProviderState::OpenAiResponses { output, .. })
                if output.len() == 1 && output[0]["encrypted_content"] == "opaque"
        ));
        // A completed response that carries nothing is still a real failure.
        assert!(
            ResponseState::default()
                .finish(json!({"status":"completed","output":[{"type":"reasoning"}]}))
                .is_err()
        );
        // That failure has to explain itself: a dropped turn records no usage
        // or status anywhere else, so the guard message is the only evidence
        // the incident leaves behind.
        let failure = ResponseState::default()
            .finish(json!({
                "status": "completed",
                "output": [{"type":"reasoning","encrypted_content":"opaque","summary":[]}],
                "usage": {
                    "input_tokens": 78323,
                    "output_tokens": 540,
                    "input_tokens_details": {"cached_tokens": 1792},
                    "output_tokens_details": {"reasoning_tokens": 512},
                },
            }))
            .expect_err("a completed response with no answer is a failure");
        let detail = failure.to_string();
        for expected in [
            "status=completed",
            "output_items=1",
            "item_types[reasoning=1]",
            "input_tokens=78323",
            "cached_input_tokens=1792",
            "output_tokens=540",
            "reasoning_tokens=512",
        ] {
            assert!(
                detail.contains(expected),
                "{expected} missing from {detail}"
            );
        }
        // Diagnostics stay metadata-only: no reasoning, encrypted or not.
        assert!(!detail.contains("opaque"));
        // An incomplete stop that is not a length cut reports its own reason
        // rather than being flattened into the same opaque failure.
        let refusal = ResponseState::default()
            .finish(json!({
                "status": "incomplete",
                "incomplete_details": {"reason": "content_filter"},
                "output": [],
            }))
            .expect_err("a non-length incomplete stop is still a failure");
        assert!(
            refusal
                .to_string()
                .contains("incomplete_reason=content_filter")
        );
        // Diagnostics must never echo backend-controlled text. An unrecognised
        // status, reason or item type could carry anything, so each one is
        // reported only as the fact that it was unrecognised.
        let secret = "sk-live-must-not-appear";
        let leaked = ResponseState::default()
            .finish(json!({
                "status": format!("weird-{secret}"),
                "incomplete_details": {"reason": format!("reason-{secret}")},
                "output": [],
            }))
            .expect_err("an unrecognised status is still a failure");
        let leaked = leaked.to_string();
        assert!(
            !leaked.contains(secret),
            "detail leaked a raw value: {leaked}"
        );
        assert!(leaked.contains("status=other"));
        assert!(leaked.contains("incomplete_reason=other"));
        // Unsupported item types are counted, never named. `finish` rejects the
        // item itself, so the guard detail is reached through the status check.
        let untyped = response_failure_detail(
            &json!({"output": [{"type": format!("tool-{secret}")}, {"no_type": true}]}),
            None,
        );
        assert!(!untyped.contains(secret), "item type leaked: {untyped}");
        assert_eq!(
            untyped,
            "status=unknown output_items=2 item_types[other=1,unknown=1]"
        );
    }

    #[test]
    fn gateway_responses_request_serializes_json_tool_output_as_string_and_omits_empty_effort() {
        let provider = CodexModelProvider {
            model: "subq-savant-1.4-free".into(),
            effort: String::new(),
        };
        let tool_json = r#"{"runtime":"python","stdout":"hello","exit_code":0}"#.to_string();
        let mut request = ModelTurnRequest {
            messages: vec![
                ModelMessage::System {
                    content: "You are Borg.".into(),
                },
                ModelMessage::User {
                    content: "check it".into(),
                    attachments: Vec::new(),
                },
                ModelMessage::Assistant {
                    content: Some("Checking.".into()),
                    reasoning_content: None,
                    reasoning_details: None,
                    tool_calls: vec![ModelToolCall {
                        id: "call_1".into(),
                        kind: "function".into(),
                        function: borg_core::ModelFunctionCall {
                            name: "runtime_exec".into(),
                            arguments: r#"{"code":"print(1)"}"#.into(),
                        },
                    }],
                    provider_state: None,
                },
                ModelMessage::Tool {
                    tool_call_id: "call_1".into(),
                    content: tool_json.clone(),
                    attachments: Vec::new(),
                },
            ],
            tools: Vec::new(),
            session_id: Some("sess-1".into()),
            prompt_cache_key: Some("sess-1".into()),
            request_id: None,
            output_schema: None,
            fast: false,
            ultrafast: false,
            turn_routing: Default::default(),
        };
        let body = provider
            .gateway_request_body(&mut request, "gateway:opencode-go")
            .expect("gateway responses body");
        assert!(
            body.get("reasoning").is_none(),
            "empty effort must omit reasoning object"
        );
        let input = body["input"].as_array().expect("input array");
        let output_item = input
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .expect("function_call_output item");
        assert_eq!(output_item["call_id"], "call_1");
        assert_eq!(output_item["output"].as_str(), Some(tool_json.as_str()));
    }
}
