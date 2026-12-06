use std::sync::{OnceLock, RwLock};
use std::time::Instant;

pub use borg_core::{CostBasis, ProviderCallUsage, ProviderChannel};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderModelCatalog {
    pub backend: &'static str,
    pub default_model: &'static str,
    pub selectable_models: &'static [(&'static str, &'static str)],
    pub effort_levels: &'static [&'static str],
}

impl ProviderModelCatalog {
    pub fn supports_model(self, model: &str) -> bool {
        self.selectable_models
            .iter()
            .any(|(candidate, _)| *candidate == model)
    }

    pub fn supports_effort(self, effort: &str) -> bool {
        self.effort_levels.contains(&effort)
    }
}

pub const CODEX_SELECTABLE_MODELS: [(&str, &str); 7] = [
    ("gpt-6.2-astra", "Astra 6.2"),
    ("gpt-6.2-sol", "Sol 6.2"),
    ("gpt-6-astra", "Astra"),
    ("gpt-6.1-sol", "Sol 6.1"),
    ("gpt-6.1-terra", "Terra 6.1"),
    ("gpt-6-sol", "Sol"),
    ("gpt-6-luna", "Luna"),
];
pub const CODEX_EFFORT_LEVELS: [&str; 7] =
    ["none", "low", "medium", "high", "xhigh", "max", "ultra"];
pub const CODEX_MODEL_CATALOG: ProviderModelCatalog = ProviderModelCatalog {
    backend: "codex",
    default_model: "gpt-6.1-sol",
    selectable_models: &CODEX_SELECTABLE_MODELS,
    effort_levels: &CODEX_EFFORT_LEVELS,
};

pub const CLAUDE_SELECTABLE_MODELS: [(&str, &str); 4] = [
    ("claude-opus-5-5", "Opus 5.5"),
    ("claude-sonnet-5-5", "Sonnet 5.5"),
    ("claude-haiku-5-5", "Haiku 5.5"),
    ("claude-fable-5-2", "Fable 5.2"),
];
pub const CLAUDE_EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
pub const CLAUDE_MODEL_CATALOG: ProviderModelCatalog = ProviderModelCatalog {
    backend: "claude",
    default_model: "claude-opus-5-5",
    selectable_models: &CLAUDE_SELECTABLE_MODELS,
    effort_levels: &CLAUDE_EFFORT_LEVELS,
};

/// Model families exposed through the official Antigravity CLI. ACP verifies
/// the exact model and effort against the signed-in account.
pub const GEMINI_SELECTABLE_MODELS: [(&str, &str); 3] = [
    ("gemini-4-neon", "Gemini 4 Neon"),
    ("gemini-4-carbon", "Gemini 4 Carbon"),
    ("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
];
pub const GEMINI_EFFORT_LEVELS: [&str; 4] = ["low", "medium", "high", "xhigh"];
pub const GEMINI_MODEL_CATALOG: ProviderModelCatalog = ProviderModelCatalog {
    backend: "gemini",
    default_model: "gemini-4-neon",
    selectable_models: &GEMINI_SELECTABLE_MODELS,
    effort_levels: &GEMINI_EFFORT_LEVELS,
};

pub const MUSE_EFFORT_LEVELS: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];
pub const MUSE_MODEL_CATALOG: ProviderModelCatalog = ProviderModelCatalog {
    backend: "muse",
    default_model: "muse-spark-1.2",
    selectable_models: MUSE_MODELS,
    effort_levels: &MUSE_EFFORT_LEVELS,
};
pub const MODEL_CATALOGS: [ProviderModelCatalog; 4] = [
    CODEX_MODEL_CATALOG,
    CLAUDE_MODEL_CATALOG,
    GEMINI_MODEL_CATALOG,
    MUSE_MODEL_CATALOG,
];

pub fn model_catalog_for_backend(backend: &str) -> Option<ProviderModelCatalog> {
    MODEL_CATALOGS
        .iter()
        .copied()
        .find(|catalog| catalog.backend == backend)
}

/// The effort ladder every provider is mapped onto, cheapest first.
///
/// Effort is a single ordered axis with fixed rungs; "reasoning off" is not a
/// rung on it but a separate switch, because a model that cannot be turned off
/// still exposes the same rungs. Keeping the two apart is what lets a
/// mandatory model and an optional one share one ladder.
/// The effort levels a gateway-hosted `model` accepts, exactly as the gateway
/// reports them.
///
/// The catalog already answers this per model, already in descending effort
/// order, so it is used verbatim. Borg keeps no ladder of its own here: a
/// local list would need a new rung every time a vendor invents one, and would
/// be wrong for most of the models behind the gateway regardless. The live
/// catalog carries 26 distinct vocabularies across its reasoning models.
///
/// `None` means the catalog says nothing about this model, which is different
/// from a model that publishes an empty vocabulary.
pub fn gateway_effort_levels(model: &str, entries: &[DynamicModelEntry]) -> Option<Vec<String>> {
    let entry = entries.iter().find(|entry| entry.id == model)?;
    entry.supported_efforts.clone()
}

/// The effort to send when a model requires reasoning and none was requested.
///
/// A model the gateway marks `mandatory` refuses a request that omits
/// reasoning, and the refusal arrives as an empty stream rather than a
/// message. Its own `default_effort` is the level it applies in that case, so
/// that is what goes on the wire. Returns `None` for a model that does not
/// require reasoning, where omitting the field is correct.
pub fn gateway_required_effort(backend: &str, model: &str) -> Option<String> {
    let entries = match backend {
        "openrouter" => openrouter_model_entries(),
        "vercel" => vercel_model_entries(),
        _ => return None,
    };
    let entry = entries.iter().find(|entry| entry.id == model)?;
    if !entry.reasoning_mandatory {
        return None;
    }
    entry
        .default_effort
        .clone()
        .or_else(|| entry.supported_efforts.as_ref()?.first().cloned())
}

/// Whether a model can run with reasoning turned off.
///
/// A mandatory model rejects `none` and `off`, so the switch must not be
/// offered for it rather than offered and refused on send.
pub fn gateway_effort_is_optional(model: &str, entries: &[DynamicModelEntry]) -> bool {
    entries
        .iter()
        .find(|entry| entry.id == model)
        .is_some_and(|entry| !entry.reasoning_mandatory)
}

pub fn elapsed_millis_u64(started_at: Instant) -> u64 {
    u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub fn codex_product_model() -> &'static str {
    CODEX_MODEL_CATALOG.default_model
}

/// The model a Claude session runs on when the user did not name one. Borg
/// pins it explicitly rather than leaving the field empty, so the session
/// records and displays the model it is actually talking to.
pub fn claude_product_model() -> &'static str {
    CLAUDE_MODEL_CATALOG.default_model
}

pub fn claude_default_effort() -> &'static str {
    "medium"
}

pub fn codex_default_effort() -> &'static str {
    "medium"
}

pub fn codex_effort_levels() -> Vec<String> {
    CODEX_MODEL_CATALOG
        .effort_levels
        .iter()
        .map(|effort| (*effort).to_string())
        .collect()
}

pub fn codex_effort_supported(value: &str) -> bool {
    CODEX_MODEL_CATALOG.supports_effort(value)
}

/// OpenRouter's capability-aware router. Individual OpenRouter model slugs
/// remain valid overrides; this default avoids coupling Borg to one vendor.
pub fn openrouter_product_model() -> &'static str {
    "openrouter/auto"
}

/// Borg's directly managed Kimi route uses one product model profile. The
/// provider adapter still accepts an explicit model so deployments can test a
/// compatible model without changing the default CLI/Web contract.
/// Borg's directly managed GLM route. The Coding Plan serves GLM-5.3 and
/// GLM-5.3-Flash; older ids are routed to those by the vendor, so pinning the
/// current one avoids a silent downgrade to Flash.
pub fn glm_product_model() -> &'static str {
    "glm-5.3"
}

pub fn kimi_product_model() -> &'static str {
    "kimi-k3"
}

pub fn kimi_default_effort() -> &'static str {
    "high"
}

/// Borg's directly managed Qwen route. The Alibaba Coding Plan's recommended
/// vision model is `qwen3.7-plus`; the plan also serves `qwen3-coder-plus` and
/// other vendors' models, which remain explicit overrides.
pub fn qwen_product_model() -> &'static str {
    "qwen3.7-plus"
}

pub fn qwen_default_effort() -> &'static str {
    "high"
}

/// The model Grok Build runs by default. Borg pins it so the session records
/// what it is actually talking to; the CLI's own default can change under it.
pub fn grok_product_model() -> &'static str {
    "grok-4.6"
}

pub fn gemini_product_model() -> &'static str {
    GEMINI_MODEL_CATALOG.default_model
}

/// Gemini 4's own default thinking level.
pub fn gemini_default_effort() -> &'static str {
    "high"
}

/// Muse Code's default model.
pub fn muse_product_model() -> &'static str {
    "muse-spark-1.2"
}

/// Muse Code models available through its subscription-compatible CLI route.
pub const MUSE_MODELS: &[(&str, &str)] = &[
    ("muse-wonder-1.0", "Muse Wonder"),
    (
        "muse-wonder-full-1.0",
        "Muse Wonder Full (subscription only)",
    ),
    ("muse-spark-1.3", "Muse Spark 1.3"),
    ("muse-spark-1.2", "Muse Spark 1.2"),
];

/// A runtime-discovered model entry for the /model picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicModelEntry {
    pub id: String,
    pub label: String,
    pub detail: Option<String>,
    /// The effort levels this model accepts, highest first, exactly as the
    /// gateway reports them. `None` means the gateway accepts any effort value;
    /// an empty vec means the model exposes no effort selection.
    pub supported_efforts: Option<Vec<String>>,
    /// When true the model rejects `none` and reasoning cannot be turned off.
    pub reasoning_mandatory: bool,
    /// The level the model applies when reasoning is requested without one.
    pub default_effort: Option<String>,
    /// The catalog states this model accepts image input. `None` means the
    /// catalog said nothing, which is not evidence of either answer; `Some`
    /// is only read from a catalog entry that declared the model's input
    /// modalities.
    pub supports_images: Option<bool>,
}

impl DynamicModelEntry {
    /// An entry with no published effort vocabulary, for models whose support
    /// is unknown. Callers must not infer levels from this.
    pub fn without_effort_support(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            detail: None,
            supported_efforts: None,
            reasoning_mandatory: false,
            default_effort: None,
            supports_images: None,
        }
    }
}

static OPENROUTER_MODEL_ENTRIES: OnceLock<RwLock<Vec<DynamicModelEntry>>> = OnceLock::new();
static OPENCODE_GO_MODEL_ENTRIES: OnceLock<RwLock<Vec<DynamicModelEntry>>> = OnceLock::new();
static OPENCODE_GO_WIRE_ROUTES: OnceLock<
    RwLock<std::collections::BTreeMap<String, OpenCodeGoWireRoute>>,
> = OnceLock::new();

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenCodeGoWireRoute {
    pub recommended_api: String,
    pub base_url: Option<String>,
}

pub fn opencode_go_wire_route(wire_model: &str) -> Option<OpenCodeGoWireRoute> {
    OPENCODE_GO_WIRE_ROUTES
        .get_or_init(|| RwLock::new(std::collections::BTreeMap::new()))
        .read()
        .ok()
        .and_then(|routes| routes.get(wire_model).cloned())
}

pub fn set_opencode_go_wire_routes(
    routes: std::collections::BTreeMap<String, OpenCodeGoWireRoute>,
) {
    if let Ok(mut current) = OPENCODE_GO_WIRE_ROUTES
        .get_or_init(|| RwLock::new(std::collections::BTreeMap::new()))
        .write()
    {
        *current = routes;
    }
}

pub(crate) fn opencode_go_wire_routes_from_response(
    payload: &serde_json::Value,
) -> std::collections::BTreeMap<String, OpenCodeGoWireRoute> {
    let mut routes = std::collections::BTreeMap::new();
    let Some(data) = payload.get("data").and_then(serde_json::Value::as_array) else {
        return routes;
    };
    for model in data {
        let Some(id) = model
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let Some(recommended_api) = model
            .get("recommended_api")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|api| !api.is_empty())
        else {
            continue;
        };
        let base_url = model
            .get("api")
            .and_then(|api| api.get(recommended_api))
            .and_then(|spec| spec.get("base_url"))
            .and_then(serde_json::Value::as_str)
            .map(|url| url.trim().trim_end_matches('/').to_string())
            .filter(|url| !url.is_empty());
        routes.insert(
            id.to_string(),
            OpenCodeGoWireRoute {
                recommended_api: recommended_api.to_string(),
                base_url,
            },
        );
    }
    routes
}

pub fn opencode_go_model_entries() -> Vec<DynamicModelEntry> {
    OPENCODE_GO_MODEL_ENTRIES
        .get_or_init(|| RwLock::new(Vec::new()))
        .read()
        .map(|entries| entries.clone())
        .unwrap_or_default()
}

/// Seed the cached Go catalog, mirroring [`set_openrouter_model_entries`].
pub fn set_opencode_go_model_entries(entries: Vec<DynamicModelEntry>) {
    if let Ok(mut current) = OPENCODE_GO_MODEL_ENTRIES
        .get_or_init(|| RwLock::new(Vec::new()))
        .write()
    {
        *current = entries;
    }
}

pub async fn refresh_opencode_go_model_catalog() -> anyhow::Result<Vec<DynamicModelEntry>> {
    let response = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?
        .get("https://opencode.ai/zen/go/v1/models")
        .send()
        .await?
        .error_for_status()?;
    let payload: serde_json::Value = serde_json::from_str(
        &crate::provider::read_provider_success_response_text(response).await?,
    )?;
    let routes = opencode_go_wire_routes_from_response(&payload);
    set_opencode_go_wire_routes(routes);
    let mut entries = openrouter_model_entries_from_response(&payload);
    for entry in &mut entries {
        entry.id = format!("opencode-go/{}", entry.id);
        let mut detail = "OpenCode Go subscription · uses your Go allowance".to_string();
        if entry.supports_images == Some(false) {
            detail.push_str(" · text-only");
        }
        entry.detail = Some(detail);
    }
    anyhow::ensure!(
        !entries.is_empty(),
        "OpenCode Go returned no models; try /model again"
    );
    *OPENCODE_GO_MODEL_ENTRIES
        .get_or_init(|| RwLock::new(Vec::new()))
        .write()
        .map_err(|_| anyhow::anyhow!("OpenCode Go catalog lock unavailable"))? = entries.clone();
    Ok(entries)
}

fn openrouter_model_entries_store() -> &'static RwLock<Vec<DynamicModelEntry>> {
    OPENROUTER_MODEL_ENTRIES.get_or_init(|| RwLock::new(Vec::new()))
}

/// Return the last successfully fetched OpenRouter catalog for synchronous UI
/// callers. An empty result means the catalog has not been fetched or the
/// request failed; callers must retain the current/manual model fallback.
pub fn openrouter_model_entries() -> Vec<DynamicModelEntry> {
    openrouter_model_entries_store()
        .read()
        .map(|entries| entries.clone())
        .unwrap_or_default()
}

pub fn set_openrouter_model_entries(entries: Vec<DynamicModelEntry>) {
    if let Ok(mut current) = openrouter_model_entries_store().write() {
        *current = entries;
    }
}

/// Fetch OpenRouter's current model catalog when credentials are configured.
/// Failure is returned to the caller so startup can keep the manual/current
/// model path usable without making the network a prerequisite for the TUI.
pub async fn refresh_openrouter_model_catalog() -> anyhow::Result<Vec<DynamicModelEntry>> {
    let Some(api_key) =
        crate::credentials::api_key(crate::credentials::ApiKeyCredential::OpenRouter)
    else {
        set_openrouter_model_entries(Vec::new());
        return Ok(Vec::new());
    };
    let base = std::env::var("BORG_OPENROUTER_BASE_URL")
        .unwrap_or_else(|_| "https://openrouter.ai/api/v1".to_string());
    let endpoint = format!("{}/models", base.trim_end_matches('/'));
    let response = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .build()?
        .get(endpoint)
        .bearer_auth(api_key)
        .send()
        .await?;
    let status = response.status();
    anyhow::ensure!(
        status.is_success(),
        "OpenRouter model catalog returned HTTP {status}"
    );
    let payload: serde_json::Value = response.json().await?;
    let entries = openrouter_model_entries_from_response(&payload);
    set_openrouter_model_entries(entries.clone());
    Ok(entries)
}

pub(crate) fn openrouter_model_entries_from_response(
    payload: &serde_json::Value,
) -> Vec<DynamicModelEntry> {
    let mut entries = payload
        .get("data")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let id = model.get("id")?.as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            let label = model
                .get("name")
                .and_then(serde_json::Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(id)
                .trim()
                .to_string();
            let mut details = Vec::new();
            if let Some(context) = model
                .get("context_length")
                .and_then(serde_json::Value::as_u64)
            {
                details.push(format!("{context} context"));
            }
            if let Some(description) = model
                .get("description")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|description| !description.is_empty())
            {
                details.push(description.to_string());
            }
            let reasoning = model.get("reasoning");
            // The Go route states input modalities directly; OpenRouter nests
            // them under `architecture`. Either way the fact is whether
            // "image" is an accepted input, and a payload that says nothing
            // leaves it unknown rather than defaulting to either answer.
            let input_modalities = model
                .get("modalities")
                .and_then(|modalities| modalities.get("input"))
                .and_then(serde_json::Value::as_array)
                .or_else(|| {
                    model
                        .get("architecture")
                        .and_then(|architecture| architecture.get("input_modalities"))
                        .and_then(serde_json::Value::as_array)
                });
            Some(DynamicModelEntry {
                id: id.to_string(),
                label,
                detail: (!details.is_empty()).then(|| details.join(" · ")),
                supported_efforts: reasoning
                    .and_then(|reasoning| reasoning.get("supported_efforts"))
                    .and_then(|efforts| efforts.as_array())
                    .map(|efforts| {
                        efforts
                            .iter()
                            .filter_map(serde_json::Value::as_str)
                            .map(str::to_string)
                            .collect()
                    }),
                reasoning_mandatory: reasoning
                    .and_then(|reasoning| reasoning.get("mandatory"))
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                default_effort: reasoning
                    .and_then(|reasoning| reasoning.get("default_effort"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                supports_images: input_modalities.map(|modalities| {
                    // Two spellings are in the wild: OpenRouter writes "image", while the Go route
                    // lists MIME types ("image/png", "image/jpeg", ...). Matching only the bare word
                    // made every Go entry look text-only, so a vision model's images were withheld.
                    modalities.iter().any(|modality| {
                        modality
                            .as_str()
                            .is_some_and(|name| name == "image" || name.starts_with("image/"))
                    })
                }),
            })
        })
        .collect::<Vec<_>>();
    entries.sort_by_cached_key(|entry| entry.label.to_lowercase());
    entries.dedup_by(|left, right| left.id == right.id);
    entries
}

/// Space Bunny Alpha's published vocabulary, verbatim from the live
/// OpenRouter catalog. The failure mode this guards: a per-provider effort
/// list offered `none` and `minimal`, which this model rejects, and omitted
/// `xhigh`, which it accepts. Every level the picker shows must be one the
/// model reports.
#[test]
fn gateway_effort_levels_follow_the_model_not_the_provider() {
    let entries = openrouter_model_entries_from_response(&serde_json::json!({
        "data": [{
            "id": "stealth/space-bunny-alpha",
            "name": "Stealth: Space Bunny Alpha",
            "reasoning": {
                "mandatory": true,
                "supported_efforts": ["max", "xhigh", "high", "medium", "low"],
                "default_effort": "max",
            },
        }],
    }));
    // Used verbatim, in the gateway's own descending order.
    assert_eq!(
        gateway_effort_levels("stealth/space-bunny-alpha", &entries),
        Some(vec![
            "max".to_string(),
            "xhigh".to_string(),
            "high".to_string(),
            "medium".to_string(),
            "low".to_string(),
        ])
    );
    // A mandatory model rejects `none`, so the off switch stays unavailable
    // rather than being offered and refused on send.
    assert!(!gateway_effort_is_optional(
        "stealth/space-bunny-alpha",
        &entries
    ));
}

/// `ultra` is a Codex rung, not a gateway one, and is never invented for a
/// model that did not report it. Offering it to a model that only reports
/// `max` would reintroduce the phantom-level bug this replaced.
#[test]
fn ultra_is_never_synthesized_from_max() {
    let entries = openrouter_model_entries_from_response(&serde_json::json!({
        "data": [{
            "id": "vendor/only-max",
            "name": "Only Max",
            "reasoning": { "supported_efforts": ["max", "high"] },
        }],
    }));
    let levels = gateway_effort_levels("vendor/only-max", &entries).expect("levels");
    assert!(levels.contains(&"max".to_string()));
    assert!(!levels.contains(&"ultra".to_string()));
}

/// A model the catalog never listed is unknown, not unrestricted.
#[test]
fn an_uncatalogued_model_offers_no_levels() {
    assert_eq!(gateway_effort_levels("never/seen", &[]), None);
}

static VERCEL_MODEL_ENTRIES: OnceLock<RwLock<Vec<DynamicModelEntry>>> = OnceLock::new();

/// Vercel's one base URL serves the whole gateway, so the lane needs no
/// per-vendor configuration.
pub const VERCEL_GATEWAY_BASE_URL: &str = "https://ai-gateway.vercel.sh/v1";

fn vercel_model_entries_store() -> &'static RwLock<Vec<DynamicModelEntry>> {
    VERCEL_MODEL_ENTRIES.get_or_init(|| RwLock::new(Vec::new()))
}

/// Return the last successfully fetched Vercel catalog for synchronous UI
/// callers. Empty means unfetched or failed, exactly as for OpenRouter.
pub fn vercel_model_entries() -> Vec<DynamicModelEntry> {
    vercel_model_entries_store()
        .read()
        .map(|entries| entries.clone())
        .unwrap_or_default()
}

pub fn set_vercel_model_entries(entries: Vec<DynamicModelEntry>) {
    if let Ok(mut current) = vercel_model_entries_store().write() {
        *current = entries;
    }
}

/// Fetch the Vercel AI Gateway catalog when a key is configured. Failure is
/// returned so startup can keep the manual/current model path usable.
pub async fn refresh_vercel_model_catalog() -> anyhow::Result<Vec<DynamicModelEntry>> {
    let Some(api_key) = crate::credentials::api_key(crate::credentials::ApiKeyCredential::Vercel)
    else {
        set_vercel_model_entries(Vec::new());
        return Ok(Vec::new());
    };
    let base = std::env::var("BORG_VERCEL_BASE_URL")
        .unwrap_or_else(|_| VERCEL_GATEWAY_BASE_URL.to_string());
    let endpoint = format!("{}/models", base.trim_end_matches('/'));
    let response = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .build()?
        .get(endpoint)
        .bearer_auth(api_key)
        .send()
        .await?;
    let status = response.status();
    anyhow::ensure!(
        status.is_success(),
        "Vercel AI Gateway model catalog returned HTTP {status}"
    );
    let payload: serde_json::Value = response.json().await?;
    let entries = vercel_model_entries_from_response(&payload);
    set_vercel_model_entries(entries.clone());
    Ok(entries)
}

/// Vercel publishes every gateway model on one endpoint, not just the chat
/// ones: of 390 entries only 264 are `language`, the rest being embedding,
/// reranking, image, video, realtime, speech and transcription models that
/// cannot answer a chat completion. Those must not reach the picker.
fn vercel_model_entries_from_response(payload: &serde_json::Value) -> Vec<DynamicModelEntry> {
    let mut entries = payload
        .get("data")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|model| {
            !matches!(
                model.get("type").and_then(serde_json::Value::as_str),
                Some(kind) if kind != "language"
            )
        })
        .filter_map(|model| {
            let id = model.get("id")?.as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            let label = model
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(id)
                .to_string();
            let mut details = Vec::new();
            if let Some(context) = model
                .get("context_window")
                .and_then(serde_json::Value::as_u64)
            {
                details.push(format!("{context} context"));
            }
            if let Some(description) = model
                .get("description")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|description| !description.is_empty())
            {
                details.push(description.to_string());
            }
            let reasoning = model.get("reasoning");
            Some(DynamicModelEntry {
                id: id.to_string(),
                label,
                detail: (!details.is_empty()).then(|| details.join(" · ")),
                supported_efforts: reasoning
                    .and_then(|reasoning| reasoning.get("supported_efforts"))
                    .and_then(|efforts| efforts.as_array())
                    .map(|efforts| {
                        efforts
                            .iter()
                            .filter_map(serde_json::Value::as_str)
                            .map(str::to_string)
                            .collect()
                    }),
                reasoning_mandatory: reasoning
                    .and_then(|reasoning| reasoning.get("mandatory"))
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                default_effort: reasoning
                    .and_then(|reasoning| reasoning.get("default_effort"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                // Vercel's model list types models rather than stating input
                // modalities, so image support stays unknown here.
                supports_images: None,
            })
        })
        .collect::<Vec<_>>();
    entries.sort_by_cached_key(|entry| entry.label.to_lowercase());
    entries.dedup_by(|left, right| left.id == right.id);
    entries
}

/// Return dynamic model entries for `backend` given a set of discovered models.
///
/// Returns an empty vec for any backend that has a compile-time const catalog,
/// because those backends must never mix with the dynamic arm.
///
/// For an open-ended backend (including `"openai-compatible"`) the rules are:
/// * `current` is emitted first when `Some`.
/// * `discovered` entries follow, deduped by `id` against `current`.
pub fn dynamic_models_for_backend(
    backend: &str,
    current: Option<&str>,
    discovered: &[DynamicModelEntry],
) -> Vec<DynamicModelEntry> {
    // If the backend has a const catalog, return nothing — those backends are
    // handled by the existing provider_catalog arm.
    if model_catalog_for_backend(backend).is_some() {
        return Vec::new();
    }

    // The catalog backend names are stable wire names. Accept the historical
    // display-label spelling too because picker callers may be older than the
    // runtime API, but keep the fixed catalogs on their existing path above.
    let open_ended = matches!(
        backend,
        "openai-compatible"
            | "opencode"
            | "open-ai-compatible"
            | "OpenAI-compatible"
            | "Open-ai-compatible"
            | "openrouter"
            | "open-router"
            | "OpenRouter"
            | "vercel"
            | "Vercel"
            | "vercel-ai-gateway"
    );
    if !open_ended {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    if let Some(cur) = current.filter(|current| !current.is_empty()) {
        if let Some(discovered_entry) = discovered.iter().find(|entry| entry.id == cur) {
            out.push(discovered_entry.clone());
        } else {
            out.push(DynamicModelEntry {
                id: cur.to_string(),
                label: cur.to_string(),
                detail: None,
                // A model the catalog never listed has no published effort
                // support, so no levels are claimed for it.
                supported_efforts: None,
                reasoning_mandatory: false,
                default_effort: None,
                supports_images: None,
            });
        }
        seen_ids.insert(cur.to_string());
    }
    for entry in discovered {
        if seen_ids.insert(entry.id.clone()) {
            out.push(entry.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_defaults_use_sol_6_1_at_medium_effort() {
        assert_eq!(codex_product_model(), "gpt-6.1-sol");
        assert_eq!(codex_default_effort(), "medium");
        assert!(codex_effort_supported(codex_default_effort()));
        assert!(codex_effort_supported("none"));
    }

    #[test]
    fn dynamic_models_codex_backend_returns_empty() {
        let result = dynamic_models_for_backend("codex", Some("gpt-5.6-luna"), &[]);
        assert!(result.is_empty());
    }

    #[test]
    fn dynamic_models_claude_backend_returns_empty() {
        let result = dynamic_models_for_backend("claude", None, &[]);
        assert!(result.is_empty());
    }

    #[test]
    fn dynamic_models_openai_compatible_current_first() {
        let current = "qwen3.6:35b-a3b";
        let discovered = vec![
            DynamicModelEntry::without_effort_support("llama4".to_string(), "Llama 4".to_string()),
            DynamicModelEntry::without_effort_support("mixtral".to_string(), "Mixtral".to_string()),
        ];
        let result = dynamic_models_for_backend("openai-compatible", Some(current), &discovered);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].id, current);
        assert_eq!(result[1].id, "llama4");
        assert_eq!(result[2].id, "mixtral");
    }

    #[test]
    fn dynamic_models_openai_compatible_no_current() {
        let discovered = vec![DynamicModelEntry::without_effort_support(
            "qwen3".to_string(),
            "Qwen 3".to_string(),
        )];
        let result = dynamic_models_for_backend("openai-compatible", None, &discovered);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "qwen3");
    }

    #[test]
    fn dynamic_models_openrouter_current_and_catalog_are_available() {
        let entries = vec![DynamicModelEntry::without_effort_support(
            "anthropic/claude-sonnet".to_string(),
            "Claude Sonnet".to_string(),
        )];
        let result = dynamic_models_for_backend("openrouter", Some("openrouter/auto"), &entries);
        assert_eq!(result[0].id, "openrouter/auto");
        assert_eq!(result[1], entries[0]);
    }

    #[test]
    fn openrouter_catalog_response_preserves_model_details() {
        let entries = openrouter_model_entries_from_response(&serde_json::json!({
            "data": [
                {
                    "id": "z/model",
                    "name": "Z Model",
                    "context_length": 128000,
                    "description": "A coding model"
                },
                {
                    "id": "a/model",
                    "name": "A Model",
                    "context_length": 32000
                },
                {
                    "id": "a/model",
                    "name": "Duplicate"
                }
            ]
        }));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "a/model");
        assert_eq!(entries[1].label, "Z Model");
        assert!(
            entries[1].detail.as_deref().is_some_and(
                |detail| detail.contains("128000 context") && detail.contains("coding")
            )
        );
    }

    /// The Go route's model list states input modalities directly, and a
    /// text-only entry is what the image-withholding decision reads. The
    /// verbatim shapes come from the live `/zen/go/v1/models` payload; the
    /// OpenRouter spelling is checked too because the same parser reads it.
    #[test]
    fn catalog_input_modalities_answer_image_support() {
        let entries = openrouter_model_entries_from_response(&serde_json::json!({
            "data": [
                {
                    "id": "glm-5.3",
                    "name": "GLM-5.3",
                    "modalities": { "input": ["text"], "output": ["text"] }
                },
                {
                    "id": "qwen3.7-vl",
                    "name": "Qwen3.7 VL",
                    "modalities": { "input": ["text", "image"], "output": ["text"] }
                },
                {
                    "id": "deepseek-v4.1-flash",
                    "name": "DeepSeek V4.1 Flash",
                    "modalities": {
                        "input": ["text", "image/jpeg", "image/png", "image/gif", "image/webp"],
                        "output": ["text"]
                    }
                },
                {
                    "id": "openrouter/vision",
                    "name": "Vision",
                    "architecture": { "input_modalities": ["text", "image"] }
                },
                {
                    "id": "silent",
                    "name": "Says Nothing"
                }
            ]
        }));
        let find = |id: &str| entries.iter().find(|entry| entry.id == id).unwrap();
        assert_eq!(find("glm-5.3").supports_images, Some(false));
        assert_eq!(find("qwen3.7-vl").supports_images, Some(true));
        // The Go route spells the same fact as MIME types.
        assert_eq!(find("deepseek-v4.1-flash").supports_images, Some(true));
        assert_eq!(find("openrouter/vision").supports_images, Some(true));
        // A catalog entry that declares no modalities is unknown, not "no".
        assert_eq!(find("silent").supports_images, None);
    }

    #[test]
    fn opencode_go_catalog_extracts_recommended_api_and_base_url() {
        let routes = opencode_go_wire_routes_from_response(&serde_json::json!({
            "data": [
                {
                    "id": "subq-savant-1.4-free",
                    "type": "chat",
                    "recommended_api": "responses",
                    "api": {
                        "responses": {
                            "base_url": "https://opencode.ai/inference/go/openai/v1/"
                        }
                    }
                },
                {
                    "id": "deepseek-v4.1-flash",
                    "type": "chat",
                    "recommended_api": "chat-completions",
                    "api": {
                        "chat-completions": {
                            "base_url": "https://opencode.ai/inference/go/openai/v1"
                        }
                    }
                }
            ]
        }));
        assert_eq!(
            routes.get("subq-savant-1.4-free"),
            Some(&OpenCodeGoWireRoute {
                recommended_api: "responses".to_string(),
                base_url: Some("https://opencode.ai/inference/go/openai/v1".to_string()),
            })
        );
        assert_eq!(
            routes.get("deepseek-v4.1-flash"),
            Some(&OpenCodeGoWireRoute {
                recommended_api: "chat-completions".to_string(),
                base_url: Some("https://opencode.ai/inference/go/openai/v1".to_string()),
            })
        );
    }

    #[test]
    fn dynamic_models_dedup_when_current_in_discovered() {
        let current = "llama4";
        let discovered = vec![
            DynamicModelEntry::without_effort_support("llama4".to_string(), "Llama 4".to_string()),
            DynamicModelEntry::without_effort_support("qwen3".to_string(), "Qwen 3".to_string()),
        ];
        let result = dynamic_models_for_backend("openai-compatible", Some(current), &discovered);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].id, current); // current first
        assert_eq!(result[1].id, "qwen3"); // llama4 deduped out
    }

    #[test]
    fn dynamic_models_dedup_repeated_discovered_ids_and_keeps_current_details() {
        let current = "llama4";
        let discovered = vec![
            DynamicModelEntry::without_effort_support(
                current.to_string(),
                "Llama 4 · Q4_K_M".to_string(),
            ),
            DynamicModelEntry::without_effort_support("qwen3".to_string(), "Qwen 3".to_string()),
            DynamicModelEntry::without_effort_support(
                "qwen3".to_string(),
                "Duplicate Qwen 3".to_string(),
            ),
        ];
        let result = dynamic_models_for_backend("openai-compatible", Some(current), &discovered);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].label, "Llama 4 · Q4_K_M");
        assert_eq!(result[1].id, "qwen3");
    }

    #[test]
    fn dynamic_models_unknown_backend_returns_empty() {
        let result = dynamic_models_for_backend("unknown-backend", Some("foo"), &[]);
        assert!(result.is_empty());
    }

    /// Vercel publishes embedding, reranking, image, video, realtime, speech
    /// and transcription models on the same endpoint as chat. Offering any of
    /// them in the picker would fail on the first call, so the `language` type
    /// is the filter that keeps the picker usable.
    #[test]
    fn vercel_catalog_keeps_only_language_models() {
        let entries = vercel_model_entries_from_response(&serde_json::json!({
            "data": [
                {
                    "id": "stealth/pixel-canary",
                    "name": "Pixel Canary",
                    "type": "language",
                    "context_window": 262144,
                    "description": "Anonymous coding model."
                },
                {
                    "id": "alibaba/qwen3-embedding-0.6b",
                    "name": "Qwen3 Embedding",
                    "type": "embedding"
                },
                { "id": "openai/sora-2", "name": "Sora 2", "type": "video" },
                { "id": "openai/gpt-6-astra", "type": "language" }
            ]
        }));
        let ids = entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["openai/gpt-6-astra", "stealth/pixel-canary"]);
        let pixel = entries
            .iter()
            .find(|entry| entry.id == "stealth/pixel-canary")
            .expect("Pixel Canary");
        assert_eq!(pixel.label, "Pixel Canary");
        assert_eq!(
            pixel.detail.as_deref(),
            Some("262144 context · Anonymous coding model.")
        );
        // A model with no `name` still lists, under its id.
        let unnamed = entries
            .iter()
            .find(|entry| entry.id == "openai/gpt-6-astra")
            .expect("unnamed model");
        assert_eq!(unnamed.label, "openai/gpt-6-astra");
    }

    #[test]
    fn vercel_backend_lists_discovered_models() {
        let entries = vec![DynamicModelEntry::without_effort_support(
            "stealth/pixel-canary".to_string(),
            "Pixel Canary".to_string(),
        )];
        let result = dynamic_models_for_backend("vercel", None, &entries);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "stealth/pixel-canary");
    }
}
