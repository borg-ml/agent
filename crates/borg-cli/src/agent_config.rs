use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use borg_core::compaction::{CompactionBudgetOverride, CompactionBudgetPolicy};
use borg_core::warming::CacheWarmingMode;
use borg_provider::provider::{MISTRAL_VIBE_ENDPOINT, MISTRAL_VIBE_KEY_ENV, MISTRAL_VIBE_MODEL};
use borg_ui::providers::ConfiguredProvider;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct AgentConfig {
    pub(crate) capabilities: CapabilityConfig,
    pub(crate) prompt: PromptConfig,
    pub(crate) extensions: ExtensionConfig,
    pub(crate) team: TeamConfig,
    pub(crate) commands: CommandConfig,
    pub(crate) keybindings: KeybindingConfig,
    pub(crate) mcp: McpConfig,
    pub(crate) approvals: ApprovalConfig,
    pub(crate) updates: UpdateConfig,
    pub(crate) compaction: CompactionConfig,
    pub(crate) warming: WarmingConfig,
    pub(crate) shell: ShellConfig,
    pub(crate) git: GitConfig,
    pub(crate) local: LocalProviderConfig,
    /// Ordered model fallback chains.
    pub(crate) models: ModelsConfig,
    /// Named OpenAI-compatible routes. The durable session keeps the generic
    /// native provider kind and records the stable `provider/model` alias.
    pub(crate) providers: BTreeMap<String, ConfiguredProvider>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PromptConfig {
    pub(crate) append: String,
}

/// `[models]`: the ordered routes a session falls back through when a model
/// reaches its usage limit.
///
/// ```toml
/// [models]
/// fallback = ["claude-opus-5-5@max", "chain:subscriptions", "opencode-go/deepseek-v4.1"]
///
/// [models.chains]
/// subscriptions = ["gpt-6-sol@xhigh"]
/// paid = [{ route = "anthropic/claude-opus-5-5", allow_api_billing = true }]
/// ```
///
/// Entries are route specs (`model`, `model@effort`, `provider/model@effort`),
/// `chain:<name>` to include a named chain, or a table to opt a route into
/// API billing. Includes may nest; a route listed twice keeps its first place.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct ModelsConfig {
    pub(crate) fallback: Vec<RouteEntry>,
    pub(crate) chains: BTreeMap<String, Vec<RouteEntry>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub(crate) enum RouteEntry {
    Spec(String),
    Route {
        route: String,
        #[serde(default)]
        allow_api_billing: bool,
    },
}

impl ModelsConfig {
    /// The chain as it is written in the file: plain route specs, in order.
    pub(crate) fn specs(&self) -> Vec<String> {
        self.fallback
            .iter()
            .map(|entry| match entry {
                RouteEntry::Spec(spec) => spec.trim().to_string(),
                RouteEntry::Route { route, .. } => route.trim().to_string(),
            })
            .collect()
    }

    /// Whether this chain is a plain list a settings screen may rewrite.
    ///
    /// `chain:` includes and per-route tables carry grouping and billing
    /// intent that a flat editor would silently drop, so those chains stay
    /// hand-edited rather than being flattened by a form.
    pub(crate) fn is_flat(&self) -> bool {
        self.fallback.iter().all(|entry| match entry {
            RouteEntry::Spec(spec) => !spec.trim().starts_with("chain:"),
            RouteEntry::Route { .. } => false,
        })
    }

    /// Expand the fallback chain into the flat, ordered list a session runs.
    pub(crate) fn resolve(&self) -> Result<Vec<borg_remote::ModelRoute>> {
        let mut routes = Vec::new();
        self.expand(&self.fallback, &mut Vec::new(), &mut routes)?;
        Ok(routes)
    }

    fn expand(
        &self,
        entries: &[RouteEntry],
        including: &mut Vec<String>,
        routes: &mut Vec<borg_remote::ModelRoute>,
    ) -> Result<()> {
        for entry in entries {
            let (spec, allow_api_billing) = match entry {
                RouteEntry::Spec(spec) => (spec.as_str(), false),
                RouteEntry::Route {
                    route,
                    allow_api_billing,
                } => (route.as_str(), *allow_api_billing),
            };
            if let Some(name) = spec.trim().strip_prefix("chain:") {
                let name = name.trim();
                anyhow::ensure!(
                    !including.iter().any(|open| open == name),
                    "models.chains.{name} includes itself"
                );
                let chain = self
                    .chains
                    .get(name)
                    .with_context(|| format!("models: unknown chain `{name}`"))?;
                including.push(name.to_string());
                self.expand(chain, including, routes)?;
                including.pop();
                continue;
            }
            let mut route = borg_remote::ModelRoute::parse(spec)
                .with_context(|| format!("models: invalid route `{spec}`"))?;
            route.allow_api_billing = allow_api_billing;
            if !routes.iter().any(|known| known.label() == route.label()) {
                routes.push(route);
            }
        }
        Ok(())
    }
}

/// Declarative setup for a locally hosted OpenAI-compatible server
/// (`llama-server`, vLLM, Ollama). Without this, pointing Borg at a local
/// model requires exporting `BORG_OPENAI_COMPATIBLE_*` by hand before every
/// run, which is not a configuration story.
///
/// Applied by [`AgentConfig::apply_local_provider_env`]. The process
/// environment always wins, so an explicit export or `--model` still
/// overrides the file. Values injected for one session are restored when that
/// session ends; this prevents a later session from inheriting an old local
/// endpoint or model after its config is reloaded.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct LocalProviderConfig {
    /// Base URL of the OpenAI-compatible endpoint, including `/v1`.
    /// Defaults to `http://127.0.0.1:8000/v1` in the provider when unset.
    pub(crate) base_url: Option<String>,
    /// Model name to request. For Ollama this is the tag (`qwen3.6:35b-a3b`);
    /// for `llama-server` it is whatever `/v1/models` reports.
    pub(crate) model: Option<String>,
    /// Advertised context window. The `Generic` profile reports no context
    /// metadata, so without this Borg cannot size auto-compaction and long
    /// local sessions fail at the wall instead of compacting.
    pub(crate) context_window_tokens: Option<u64>,
    /// Most local servers ignore this; the `Generic` profile is keyless.
    pub(crate) api_key: Option<String>,
    /// Path to a GGUF selected by the local-model catalog. Relative paths are
    /// resolved against the active project directory when a server is started.
    pub(crate) model_path: Option<PathBuf>,
    /// Directories offered to local-model discovery. Discovery owns the scan;
    /// this config is the shared seam for that future/runtime integration.
    pub(crate) model_dirs: Vec<PathBuf>,
    /// Read Ollama's model blobs without starting the Ollama daemon.
    pub(crate) include_ollama_store: bool,
    /// Include the user's Hugging Face cache in local-model discovery.
    pub(crate) include_hf_cache: bool,
    /// Binary used when Borg owns a local llama.cpp-compatible server.
    pub(crate) server_bin: Option<PathBuf>,
    /// Bind host for an owned server when `base_url` does not specify one.
    pub(crate) host: Option<String>,
    /// Bind port for an owned server when `base_url` does not specify one.
    pub(crate) port: Option<u16>,
    /// Start/reuse a local server for OpenAI-compatible sessions. This is
    /// opt-in so existing manually managed endpoints remain unchanged.
    pub(crate) auto_start: bool,
    /// llama-server context size. `context_window_tokens` remains the provider
    /// metadata override; when both are set, this launch setting wins.
    pub(crate) ctx_size: Option<u64>,
    /// Enable llama.cpp's Jinja chat template support for tool calling.
    pub(crate) jinja: bool,
    /// llama.cpp reasoning output format, normally `deepseek` for models that
    /// emit `reasoning_content`. `None` uses the server's default.
    pub(crate) reasoning_format: Option<String>,
}

impl Default for LocalProviderConfig {
    fn default() -> Self {
        Self {
            base_url: None,
            model: None,
            context_window_tokens: None,
            api_key: None,
            model_path: None,
            model_dirs: Vec::new(),
            include_ollama_store: false,
            include_hf_cache: false,
            server_bin: None,
            host: None,
            port: None,
            auto_start: false,
            ctx_size: None,
            jinja: true,
            reasoning_format: Some("deepseek".to_string()),
        }
    }
}

const LOCAL_PROVIDER_ENV_KEYS: [&str; 4] = [
    "BORG_OPENAI_COMPATIBLE_BASE_URL",
    "BORG_OPENAI_COMPATIBLE_MODEL",
    "BORG_OPENAI_COMPATIBLE_API_KEY",
    "BORG_OPENAI_COMPATIBLE_CONTEXT_WINDOW_TOKENS",
];

/// Restores the environment snapshot taken before a local session: the
/// `[local]` provider variables and `[shell] command`.
/// It also covers values written by the optional local-server launcher, which
/// uses the same provider variables to communicate its bound endpoint to the
/// provider adapter.
pub(crate) struct ConfiguredEnvGuard {
    previous: Vec<(&'static str, Option<OsString>)>,
}

impl Drop for ConfiguredEnvGuard {
    fn drop(&mut self) {
        for (key, value) in &self.previous {
            // SAFETY: local sessions are run serially by the CLI. The guard is
            // held for the entire session and restores exactly the snapshot it
            // took before any provider worker was started.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExtensionAccess {
    Sandboxed,
    #[default]
    Trusted,
    Native,
}

impl ExtensionAccess {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Sandboxed => "sandboxed",
            Self::Trusted => "trusted",
            Self::Native => "native",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NativeAccessPolicy {
    Deny,
    #[default]
    Prompt,
    Allow,
}

/// User-owned trust controls for extension catalogs.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct ExtensionConfig {
    /// Compatibility switch for project MCP packages.
    pub(crate) allow_project_mcp: bool,
    pub(crate) default_access: ExtensionAccess,
    pub(crate) project_access: ExtensionAccess,
    pub(crate) native_access: NativeAccessPolicy,
}

impl Default for ExtensionConfig {
    fn default() -> Self {
        Self {
            allow_project_mcp: false,
            default_access: ExtensionAccess::Trusted,
            project_access: ExtensionAccess::Sandboxed,
            native_access: NativeAccessPolicy::Prompt,
        }
    }
}

/// Opt-in autonomous-team policy. Leaving `preset` unset keeps the existing
/// manual subagent coordinator unchanged.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct TeamConfig {
    pub(crate) preset: Option<borg_remote::TeamPreset>,
    pub(crate) worker_concurrency: Option<u32>,
    pub(crate) max_total_assignments: Option<u32>,
    pub(crate) max_total_reports: Option<u32>,
    pub(crate) max_total_escalations: Option<u32>,
    pub(crate) max_specialists: Option<u32>,
    pub(crate) max_tokens: Option<u64>,
    pub(crate) max_cost_microusd: Option<u64>,
    pub(crate) max_wall_time_ms: Option<u64>,
}

/// Provider-neutral feature switches for optional Borg subsystems.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct CapabilityConfig {
    pub(crate) multiplayer: bool,
    pub(crate) subagents: bool,
    pub(crate) autonomous_team: bool,
    pub(crate) shared_work: bool,
    pub(crate) presence: bool,
    pub(crate) cloud_sync: bool,
    pub(crate) web_relay: bool,
    pub(crate) auto_resume_usage_limits: bool,
    pub(crate) watcher_yield: bool,
    /// Resume a goal that a stop or a block left parked when the human sends
    /// another message. Off by default; `/goal resume` is the explicit way.
    pub(crate) resume_paused_goal_on_message: bool,
    /// Let Claude answer a request its model refuses (for example on a
    /// cybersecurity flag) with its refusal-fallback model, labeled as such.
    /// Off by default: a refused request stops.
    pub(crate) claude_refusal_fallback: bool,
    /// Providers whose mid-turn human messages are framed with an instruction
    /// to address them next: `true` (default set), `false`, or a list.
    pub(crate) steer_reply_prompt: borg_remote::SteerReplyPrompt,
    /// Resolved from `[models]` when the config loads.
    #[serde(skip)]
    pub(crate) model_fallback: Vec<borg_remote::ModelRoute>,
}

impl Default for CapabilityConfig {
    fn default() -> Self {
        Self {
            multiplayer: true,
            subagents: true,
            autonomous_team: true,
            shared_work: true,
            presence: true,
            cloud_sync: true,
            web_relay: true,
            auto_resume_usage_limits: true,
            watcher_yield: true,
            resume_paused_goal_on_message: false,
            claude_refusal_fallback: false,
            steer_reply_prompt: borg_remote::SteerReplyPrompt::default(),
            model_fallback: Vec::new(),
        }
    }
}

impl From<&CapabilityConfig> for borg_remote::SessionCapabilities {
    fn from(value: &CapabilityConfig) -> Self {
        Self {
            desktop: false,
            director_eligible: true,
            multiplayer: value.multiplayer,
            subagents: value.subagents,
            autonomous_team: value.autonomous_team,
            shared_work: value.shared_work,
            presence: value.presence,
            cloud_sync: value.cloud_sync,
            web_relay: value.web_relay,
            auto_resume_usage_limits: value.auto_resume_usage_limits,
            watcher_yield: value.watcher_yield,
            resume_paused_goal_on_message: value.resume_paused_goal_on_message,
            model_fallback: value.model_fallback.clone(),
            steer_reply_prompt: value.steer_reply_prompt.clone(),
            provider_capabilities: Vec::new(),
            thread_titles: Default::default(),
            title_model: None,
            title_gateway: None,
            runtime_mcp_context: None,
            runtime_provider_context: None,
            system_prompt_appendix: None,
            runtime_workspace_identity: None,
            resource_limits: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct UpdateConfig {
    /// Download verified stable releases in the background for the next launch.
    pub(crate) auto_install: bool,
    /// Minimum interval between release checks.
    pub(crate) check_interval_hours: u64,
}

/// Per-model compaction budgets.
///
/// Borg sizes automatic compaction as a share of the context window, which is
/// the right default across wildly different models. It is the wrong number
/// for a specific model whose economics are known: the default reserve of a
/// 1M-token window holds back 150k tokens from every turn. A budget here
/// overrides either number in absolute tokens for one exact `provider/model`
/// pair, leaving the other on its percentage default.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct CompactionConfig {
    /// Keyed by the same `provider/model` alias Borg uses everywhere else,
    /// for example `claude/claude-opus-5-5` or
    /// `open_router/anthropic/claude-opus-5`.
    pub(crate) budgets: BTreeMap<String, CompactionBudgetOverride>,
    /// Compact as soon as an answer crosses the threshold. Off by default:
    /// the threshold is checked when the next turn starts, as Claude Code does.
    pub(crate) after_answer: bool,
    /// Compact an idle session shortly before a one-hour prompt cache expires,
    /// so the next turn does not re-read the whole context uncached.
    pub(crate) idle_before_cache_expiry: bool,
    /// The smallest context idle compaction is worth spending a summary on.
    pub(crate) idle_min_context_tokens: u64,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            budgets: BTreeMap::new(),
            after_answer: false,
            idle_before_cache_expiry: true,
            idle_min_context_tokens: 200_000,
        }
    }
}

impl CompactionConfig {
    fn idle_compaction_min_context_tokens(&self) -> Option<u64> {
        self.idle_before_cache_expiry
            .then_some(self.idle_min_context_tokens)
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WarmingConfig {
    pub(crate) mode: CacheWarmingMode,
}

/// Which interpreter agent shell commands run under.
///
/// `SHELL` is deliberately not consulted: it describes how the human talks to
/// their terminal, and on a fish host it made every agent command a fish
/// command, where `VAR=value`, heredocs, `$( )` in command position, and
/// `<`/`>` are a different language the model never chose. Leaving `command`
/// unset selects bash when it is installed, else `/bin/sh`, else the platform
/// default (PowerShell, then `ComSpec`, on Windows). `BORG_AGENT_SHELL`
/// overrides that default chain for one process; this setting outranks the
/// variable, and the resolved interpreter is fixed when a session starts.
/// The identity agent-authored commits are marked with.
///
/// The default overrides nothing. Agent commands run with the environment Borg
/// inherited, so git resolves the identity from the user's own configuration,
/// exactly as it does in an ordinary shell -- and a commit that cannot be
/// attributed fails with git's own error instead of being given a name nobody
/// chose. Setting `identity` is the whole opt-in, for marking automation on
/// purpose.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct GitConfig {
    /// `Name <email>`, the shape git accepts.
    pub(crate) identity: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ShellConfig {
    /// The interpreter: a name on `PATH`, or an absolute path. An explicitly
    /// configured shell is honored even when its dialect is not POSIX, so
    /// `fish` works for a user who wants their own shell.
    pub(crate) command: Option<String>,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            auto_install: true,
            check_interval_hours: 24,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct CommandConfig {
    /// User-defined slash-command aliases. The key omits the leading slash;
    /// the value is a built-in slash command and may include fixed arguments.
    pub(crate) aliases: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct McpConfig {
    /// Local stdio MCP servers exposed as tools to every provider.
    pub(crate) servers: BTreeMap<String, McpServerConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct McpServerConfig {
    pub(crate) enabled: bool,
    pub(crate) command: String,
    pub(crate) args: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
    /// Optional allowlist of wire names (`search`) or namespaced tool names
    /// (`mcp__docs__search`). Empty exposes every tool from the server.
    pub(crate) allowed_tools: Vec<String>,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            allowed_tools: Vec::new(),
        }
    }
}

pub(crate) use borg_ui::KeybindingConfig;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ApprovalConfig {
    /// Optional faster/cheaper model for native Auto command reviews.
    pub(crate) reviewer_model: Option<String>,
    /// Reviewer reasoning effort. Defaults to `low` when a dedicated model is set.
    pub(crate) reviewer_effort: Option<String>,
}

impl AgentConfig {
    pub(crate) fn path(explicit: Option<&Path>) -> Option<PathBuf> {
        explicit.map(Path::to_path_buf).or_else(default_path)
    }

    pub(crate) fn load(explicit: Option<&Path>) -> Result<Self> {
        let path = Self::path(explicit);
        let Some(path) = path else {
            return Ok(Self::default());
        };
        if !path.exists() && explicit.is_none() {
            return Ok(Self::default());
        }
        let source = fs::read_to_string(&path)
            .with_context(|| format!("failed to read agent config {}", path.display()))?;
        // Keys from a newer Borg load with a warning instead of refusing to
        // start: a downgrade or side-by-side install must not strand the user.
        let (config, mut unknown_keys) =
            borg_ui::preferences::from_toml_str_lenient::<Self>(&source)
                .with_context(|| format!("invalid agent config {}", path.display()))?;
        // `[scout]` and `[search]` live in this file but are read live by the
        // runtime's settings tools, not by this struct.
        unknown_keys.retain(|key| {
            let section = key.split('.').next().unwrap_or(key);
            !matches!(section, "scout" | "search")
        });
        if borg_ui::preferences::unknown_keys_changed(&path, &unknown_keys) {
            tracing::warn!(
                path = %path.display(),
                keys = %unknown_keys.join(", "),
                "agent config contains keys this Borg build does not understand; they have no effect"
            );
        }
        let mut config = config;
        config
            .validate()
            .with_context(|| format!("invalid agent config {}", path.display()))?;
        config.capabilities.model_fallback = config
            .models
            .resolve()
            .with_context(|| format!("invalid agent config {}", path.display()))?;
        Ok(config)
    }

    pub(crate) fn has_configured_model(&self, alias: &str) -> bool {
        self.providers.iter().any(|(provider_id, provider)| {
            provider.models.keys().any(|model_id| {
                format_configured_model_alias(provider_id, model_id) == alias.trim()
            })
        })
    }

    pub(crate) fn configured_model_gateways(
        &self,
    ) -> BTreeMap<String, borg_provider::provider::ModelGateway> {
        self.providers
            .iter()
            .flat_map(|(provider_id, provider)| {
                let mistral_vibe = provider.protocol == "mistral-vibe";
                let (endpoint, token) = if mistral_vibe {
                    (
                        MISTRAL_VIBE_ENDPOINT.to_string(),
                        std::env::var(MISTRAL_VIBE_KEY_ENV)
                            .unwrap_or_default()
                            .trim()
                            .to_string(),
                    )
                } else {
                    let token = provider
                        .api_key_env
                        .as_deref()
                        .and_then(|name| std::env::var(name).ok())
                        .or_else(|| borg_provider::key_accounts::custom_provider_key(provider_id))
                        .or_else(|| provider.api_key.clone())
                        .unwrap_or_default();
                    (chat_completions_endpoint(&provider.base_url), token)
                };
                provider.models.iter().map(move |(model_id, model)| {
                    let body = model
                        .body
                        .iter()
                        .map(|(key, value)| {
                            (
                                key.clone(),
                                serde_json::to_value(value)
                                    .expect("validated TOML values are JSON-compatible"),
                            )
                        })
                        .collect();
                    let variant_bodies = model
                        .variants
                        .iter()
                        .map(|(name, variant)| {
                            let body = variant
                                .body
                                .iter()
                                .map(|(key, value)| {
                                    (
                                        key.clone(),
                                        serde_json::to_value(value)
                                            .expect("validated TOML values are JSON-compatible"),
                                    )
                                })
                                .collect();
                            (name.clone(), body)
                        })
                        .collect();
                    let alias = format_configured_model_alias(provider_id, model_id);
                    let label = provider
                        .name
                        .as_deref()
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or(provider_id)
                        .to_string();
                    (
                        alias,
                        borg_provider::provider::ModelGateway {
                            endpoint: endpoint.clone(),
                            bearer_token: token.clone(),
                            mistral_vibe,
                            model: Some(model_id.clone()),
                            label: Some(label),
                            headers: provider.headers.clone(),
                            body,
                            variant_bodies,
                            context_window_tokens: model.context_window_tokens,
                            max_output_tokens: model.max_output_tokens,
                            prompt_cache_ttl_seconds: model.prompt_cache_ttl_seconds,
                        },
                    )
                })
            })
            .collect()
    }

    pub(crate) fn configured_model_entries(&self) -> Vec<borg_provider::DynamicModelEntry> {
        self.providers
            .iter()
            .flat_map(|(provider_id, provider)| {
                provider.models.iter().map(move |(model_id, model)| {
                    let alias = format_configured_model_alias(provider_id, model_id);
                    let provider_label = provider
                        .name
                        .as_deref()
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or(provider_id);
                    let model_label = model
                        .name
                        .as_deref()
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or(model_id);
                    let mut details = Vec::new();
                    if let Some(context) = model.context_window_tokens {
                        details.push(format!("{context} context"));
                    }
                    if !model.variants.is_empty() {
                        details.push(format!("{} variants", model.variants.len()));
                    }
                    borg_provider::DynamicModelEntry {
                        id: alias,
                        label: format!("{provider_label} · {model_label}"),
                        detail: (!details.is_empty()).then(|| details.join(" · ")),
                        supported_efforts: (!model.variants.is_empty())
                            .then(|| model.variants.keys().cloned().collect()),
                        reasoning_mandatory: false,
                        default_effort: None,
                        supports_images: None,
                    }
                })
            })
            .collect()
    }

    pub(crate) fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.prompt.append.len() <= 16 * 1024 && !self.prompt.append.contains('\0'),
            "prompt.append must be at most 16 KiB and contain no NUL bytes"
        );
        if let Some(worker_concurrency) = self.team.worker_concurrency {
            anyhow::ensure!(
                worker_concurrency > 0,
                "team.worker_concurrency must be positive"
            );
        }
        if self.team.preset.is_some() {
            for (name, value) in [
                (
                    "team.max_total_assignments",
                    self.team.max_total_assignments,
                ),
                ("team.max_total_reports", self.team.max_total_reports),
                (
                    "team.max_total_escalations",
                    self.team.max_total_escalations,
                ),
                ("team.max_specialists", self.team.max_specialists),
            ] {
                anyhow::ensure!(value != Some(0), "{name} must be positive when set");
            }
            for (name, value) in [
                ("team.max_tokens", self.team.max_tokens),
                ("team.max_cost_microusd", self.team.max_cost_microusd),
                ("team.max_wall_time_ms", self.team.max_wall_time_ms),
            ] {
                anyhow::ensure!(value != Some(0), "{name} must be positive when set");
            }
        }
        for (alias, target) in &self.commands.aliases {
            anyhow::ensure!(
                valid_alias(alias),
                "command alias `{alias}` must contain only ASCII letters, digits, `-`, or `_`"
            );
            anyhow::ensure!(
                target.starts_with('/') && target.len() > 1,
                "command alias `{alias}` target must be a slash command"
            );
            anyhow::ensure!(
                !target.starts_with(&format!("/{alias}")),
                "command alias `{alias}` cannot expand to itself"
            );
        }
        for (action, bindings) in self.keybindings.entries() {
            anyhow::ensure!(
                !bindings.is_empty(),
                "keybinding action `{action}` must have at least one key"
            );
            for binding in bindings {
                borg_ui::validate_key_chord(binding)
                    .with_context(|| format!("invalid `{action}` keybinding `{binding}`"))?;
            }
        }
        for (name, server) in &self.mcp.servers {
            anyhow::ensure!(
                valid_alias(name),
                "MCP server name `{name}` must contain only ASCII letters, digits, `-`, or `_`"
            );
            anyhow::ensure!(
                !server.enabled || !server.command.trim().is_empty(),
                "enabled MCP server `{name}` must define a command"
            );
            anyhow::ensure!(
                server.args.iter().all(|argument| !argument.contains('\0')),
                "MCP server `{name}` arguments cannot contain NUL bytes"
            );
            anyhow::ensure!(
                server.env.iter().all(|(key, value)| !key.is_empty()
                    && !key.contains(['=', '\0'])
                    && !value.contains('\0')),
                "MCP server `{name}` has an invalid environment entry"
            );
            anyhow::ensure!(
                server
                    .allowed_tools
                    .iter()
                    .all(|tool| valid_allowed_tool(tool)),
                "MCP server `{name}` has an invalid allowed tool"
            );
        }
        if let Some(model) = &self.approvals.reviewer_model {
            anyhow::ensure!(!model.trim().is_empty(), "reviewer_model must not be empty");
        }
        if let Some(effort) = &self.approvals.reviewer_effort {
            anyhow::ensure!(
                !effort.trim().is_empty(),
                "reviewer_effort must not be empty"
            );
        }
        for (provider_id, provider) in &self.providers {
            anyhow::ensure!(
                !is_reserved_provider_id(provider_id),
                "provider id is reserved for a built-in Borg route"
            );
            anyhow::ensure!(
                !provider.models.is_empty(),
                "configured provider must declare at least one model"
            );
            anyhow::ensure!(
                valid_alias(provider_id),
                "provider id `{provider_id}` must contain only ASCII letters, digits, `-`, or `_`"
            );
            if provider.protocol == "mistral-vibe" {
                anyhow::ensure!(
                    provider.base_url.is_empty()
                        && provider.api_key.is_none()
                        && provider.api_key_env.is_none()
                        && provider.headers.is_empty(),
                    "Mistral Vibe uses a fixed endpoint and only {MISTRAL_VIBE_KEY_ENV}"
                );
                anyhow::ensure!(
                    provider.models.len() == 1
                        && provider
                            .models
                            .get(MISTRAL_VIBE_MODEL)
                            .is_some_and(|model| {
                                model.body.is_empty()
                                    && model.variants.is_empty()
                                    && model.prompt_cache_ttl_seconds.is_none()
                            }),
                    "Mistral Vibe requires only the {MISTRAL_VIBE_MODEL} model, without body, variant, or cache overrides"
                );
            }
            anyhow::ensure!(
                provider.protocol == "mistral-vibe"
                    || matches!(
                        provider.protocol.trim().to_ascii_lowercase().as_str(),
                        "openai-compatible" | "openai_compatible"
                    ),
                "provider `{provider_id}` uses unsupported protocol `{}`",
                provider.protocol
            );
            let base_url = if provider.protocol == "mistral-vibe" {
                MISTRAL_VIBE_ENDPOINT
            } else {
                provider.base_url.trim()
            };
            anyhow::ensure!(
                base_url.starts_with("http://") || base_url.starts_with("https://"),
                "provider `{provider_id}` base_url must start with http:// or https://"
            );
            let parsed_url = url::Url::parse(base_url)
                .context("Provider base URL must be a valid HTTP(S) URL")?;
            anyhow::ensure!(
                parsed_url.host_str().is_some()
                    && parsed_url.username().is_empty()
                    && parsed_url.password().is_none()
                    && parsed_url.fragment().is_none(),
                "Provider URL needs a host and must not contain embedded credentials or a fragment. Use the API key or headers fields instead."
            );
            anyhow::ensure!(
                !base_url.contains(['\0', '\r', '\n']),
                "provider `{provider_id}` base_url contains invalid characters"
            );
            if let Some(name) = &provider.name {
                anyhow::ensure!(
                    !name.trim().is_empty(),
                    "provider `{provider_id}` name must not be empty"
                );
            }
            if let Some(api_key_env) = &provider.api_key_env {
                anyhow::ensure!(
                    valid_env_name(api_key_env),
                    "provider `{provider_id}` api_key_env is invalid"
                );
            }
            anyhow::ensure!(
                provider.headers.iter().all(|(key, value)| {
                    !key.trim().is_empty()
                        && !key.contains(['\0', '\r', '\n'])
                        && !value.contains(['\0', '\r', '\n'])
                }),
                "provider `{provider_id}` has an invalid header"
            );
            for (model_id, model) in &provider.models {
                anyhow::ensure!(
                    model_id.trim() == model_id,
                    "configured model ids cannot have leading or trailing whitespace"
                );
                anyhow::ensure!(
                    !model_id.trim().is_empty(),
                    "provider `{provider_id}` has an empty model id"
                );
                anyhow::ensure!(
                    !model_id.contains(['\0', '\r', '\n']),
                    "provider `{provider_id}` model `{model_id}` contains invalid characters"
                );
                if let Some(name) = &model.name {
                    anyhow::ensure!(
                        !name.trim().is_empty(),
                        "provider `{provider_id}` model `{model_id}` name must not be empty"
                    );
                }
                if let Some(context) = model.context_window_tokens {
                    anyhow::ensure!(
                        context > 0,
                        "provider `{provider_id}` model `{model_id}` context_window_tokens must be positive"
                    );
                }
                if let Some(max_output) = model.max_output_tokens {
                    anyhow::ensure!(
                        max_output > 0,
                        "provider `{provider_id}` model `{model_id}` max_output_tokens must be positive"
                    );
                }
                if let Some(ttl) = model.prompt_cache_ttl_seconds {
                    // Warming refreshes at ninety percent of this with a ten
                    // second margin, so anything at or under the margin has no
                    // usable moment to refresh at and would only race expiry.
                    anyhow::ensure!(
                        ttl > 10,
                        "provider `{provider_id}` model `{model_id}` prompt_cache_ttl_seconds must be greater than 10"
                    );
                }
                for (key, value) in &model.body {
                    anyhow::ensure!(
                        !key.contains(['\0', '\r', '\n']),
                        "configured body field contains invalid characters"
                    );
                    anyhow::ensure!(
                        serde_json::to_value(value).is_ok(),
                        "configured body field is not JSON-compatible"
                    );
                }
                for variant in model.variants.values() {
                    for (key, value) in &variant.body {
                        anyhow::ensure!(
                            !key.contains(['\0', '\r', '\n']),
                            "configured variant body field contains invalid characters"
                        );
                        anyhow::ensure!(
                            serde_json::to_value(value).is_ok(),
                            "configured variant body field is not JSON-compatible"
                        );
                    }
                }
                for variant in model.variants.keys() {
                    anyhow::ensure!(
                        !variant.trim().is_empty(),
                        "provider `{provider_id}` model `{model_id}` has an empty variant name"
                    );
                }
            }
        }
        anyhow::ensure!(
            (1..=24 * 30).contains(&self.updates.check_interval_hours),
            "updates.check_interval_hours must be between 1 and 720"
        );
        if let Some(base_url) = &self.local.base_url {
            let trimmed = base_url.trim();
            anyhow::ensure!(!trimmed.is_empty(), "local.base_url must not be empty");
            anyhow::ensure!(
                trimmed.starts_with("http://") || trimmed.starts_with("https://"),
                "local.base_url must start with http:// or https://"
            );
        }
        if let Some(model) = &self.local.model {
            anyhow::ensure!(!model.trim().is_empty(), "local.model must not be empty");
        }
        if let Some(context_window_tokens) = self.local.context_window_tokens {
            anyhow::ensure!(
                context_window_tokens > 0,
                "local.context_window_tokens must be positive"
            );
        }
        if let Some(model_path) = &self.local.model_path {
            anyhow::ensure!(
                !model_path.as_os_str().is_empty(),
                "local.model_path must not be empty"
            );
        }
        anyhow::ensure!(
            self.local
                .model_dirs
                .iter()
                .all(|path| !path.as_os_str().is_empty()),
            "local.model_dirs must not contain empty paths"
        );
        if let Some(server_bin) = &self.local.server_bin {
            anyhow::ensure!(
                !server_bin.as_os_str().is_empty(),
                "local.server_bin must not be empty"
            );
        }
        if let Some(host) = &self.local.host {
            anyhow::ensure!(!host.trim().is_empty(), "local.host must not be empty");
            anyhow::ensure!(
                !host.contains(['\0', ' ', '\t', '\r', '\n']),
                "local.host must not contain whitespace or NUL bytes"
            );
        }
        if self.local.port == Some(0) {
            anyhow::bail!("local.port must be between 1 and 65535");
        }
        if let Some(ctx_size) = self.local.ctx_size {
            anyhow::ensure!(ctx_size > 0, "local.ctx_size must be positive");
        }
        if let Some(reasoning_format) = &self.local.reasoning_format {
            anyhow::ensure!(
                !reasoning_format.trim().is_empty(),
                "local.reasoning_format must not be empty"
            );
            anyhow::ensure!(
                !reasoning_format.contains('\0'),
                "local.reasoning_format must not contain NUL bytes"
            );
        }
        self.compaction_budget_policy()?;
        self.validate_shell()?;
        self.validate_git_identity()?;
        Ok(())
    }

    /// `git.identity` must be `Name <email>`. A typo here would otherwise mark
    /// every agent commit with a name the operator did not write.
    fn validate_git_identity(&self) -> Result<()> {
        let Some(identity) = self
            .git
            .identity
            .as_deref()
            .map(str::trim)
            .filter(|identity| !identity.is_empty())
        else {
            return Ok(());
        };
        anyhow::ensure!(
            !identity.contains('\0'),
            "git.identity must not contain NUL bytes"
        );
        anyhow::ensure!(
            parse_git_identity(identity).is_some(),
            "git.identity must be `Name <email>`, for example `Borg Agent <agent@borg.local>`"
        );
        Ok(())
    }

    /// A configured shell that is not installed would be replaced by the
    /// default at session start, which is the one outcome the operator did not
    /// ask for. Reject it here, where the error can name the setting.
    ///
    /// The lookup is the runtime's own (`native_process::Shell::locate`), so a
    /// shell a session can find is never refused at startup, and a shell
    /// accepted here is never missing when the session runs.
    fn validate_shell(&self) -> Result<()> {
        let Some(command) = self
            .shell
            .command
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
        else {
            return Ok(());
        };
        anyhow::ensure!(
            !command.contains('\0'),
            "shell.command must not contain NUL bytes"
        );
        anyhow::ensure!(
            borg_remote::Shell::locate(command).is_some(),
            "shell.command `{command}` is not installed; install it or remove the setting to run agent commands under bash, /bin/sh, or this host's default shell"
        );
        Ok(())
    }

    /// Context windows Borg already knows from configuration, so a budget that
    /// cannot fit its model is rejected at load rather than silently clamped
    /// on the first long turn.
    fn configured_context_windows(&self) -> BTreeMap<String, u64> {
        let mut windows = BTreeMap::new();
        for (provider_id, provider) in &self.providers {
            for (model_id, model) in &provider.models {
                if let Some(tokens) = model.context_window_tokens {
                    windows.insert(format_configured_model_alias(provider_id, model_id), tokens);
                }
            }
        }
        windows
    }

    /// The runtime settings a native session actually runs on.
    ///
    /// Built in one place because every entry point that starts a native turn
    /// has to agree on what the operator's configuration means, and an
    /// executor built without these runs on defaults that look exactly like a
    /// configuration that was honored.
    pub(crate) fn local_agent_settings(&self) -> Result<borg_remote::LocalAgentSettings> {
        Ok(borg_remote::LocalAgentSettings {
            approval_reviewer_model: self.approvals.reviewer_model.clone(),
            approval_reviewer_effort: self.approvals.reviewer_effort.clone(),
            configured_model_gateways: self.configured_model_gateways(),
            compaction: self.compaction_budget_policy()?,
            compact_after_answer: self.compaction.after_answer,
            warming: self.warming.mode,
            idle_compaction_min_context_tokens: self
                .compaction
                .idle_compaction_min_context_tokens(),
            prompt_append: self.prompt.append.clone(),
            claude_refusal_fallback: self.capabilities.claude_refusal_fallback,
        })
    }

    /// Only the context policy: how compaction is sized and how the prompt
    /// cache is kept warm.
    ///
    /// Deliberately not [`Self::local_agent_settings`]. A caller that runs a
    /// session on default capabilities must keep doing exactly that, so the
    /// approval reviewer and the configured gateways stay at their defaults
    /// here. These two are different in kind: they are not
    /// capability or credential decisions, they are the numbers a turn is
    /// measured against, and a session that ignores them silently runs on
    /// values the operator already replaced.
    pub(crate) fn native_context_settings(&self) -> Result<borg_remote::LocalAgentSettings> {
        Ok(borg_remote::LocalAgentSettings {
            compaction: self.compaction_budget_policy()?,
            compact_after_answer: self.compaction.after_answer,
            warming: self.warming.mode,
            idle_compaction_min_context_tokens: self
                .compaction
                .idle_compaction_min_context_tokens(),
            ..Default::default()
        })
    }

    /// The validated per-model compaction budgets. An empty policy resolves
    /// every model to the percentage defaults.
    pub(crate) fn compaction_budget_policy(&self) -> Result<CompactionBudgetPolicy> {
        CompactionBudgetPolicy::new(
            self.compaction.budgets.clone(),
            &self.configured_context_windows(),
        )
        .map_err(anyhow::Error::from)
    }

    /// Export `[local]` settings into the process environment so the
    /// `OpenAiCompatible` provider picks them up. Existing environment values
    /// are never overwritten: an explicit export or `--model` still wins.
    ///
    /// `[shell] command` is published the same way, as `BORG_AGENT_SHELL`: the
    /// runtime resolves a session's interpreter once, when it builds that
    /// session's process manager, and it reads the environment to do it. This
    /// is the session-start hook the local agent path already calls. Unlike the
    /// provider variables it does replace an inherited value, because an
    /// explicit setting outranks the per-process override.
    pub(crate) fn apply_local_provider_env(&self) -> ConfiguredEnvGuard {
        let previous = LOCAL_PROVIDER_ENV_KEYS
            .into_iter()
            .chain([borg_remote::SHELL_ENV, borg_remote::GIT_IDENTITY_ENV])
            .map(|key| (key, std::env::var_os(key)))
            .collect();
        let entries = [
            (
                "BORG_OPENAI_COMPATIBLE_BASE_URL",
                self.local.base_url.clone(),
            ),
            ("BORG_OPENAI_COMPATIBLE_MODEL", self.local.model.clone()),
            ("BORG_OPENAI_COMPATIBLE_API_KEY", self.local.api_key.clone()),
            (
                "BORG_OPENAI_COMPATIBLE_CONTEXT_WINDOW_TOKENS",
                self.local
                    .ctx_size
                    .or(self.local.context_window_tokens)
                    .map(|value| value.to_string()),
            ),
        ];
        for (key, value) in entries {
            let Some(value) = value else {
                continue;
            };
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            if key == "BORG_OPENAI_COMPATIBLE_CONTEXT_WINDOW_TOKENS"
                && std::env::var_os("BORG_LOCAL_CTX_SIZE")
                    .is_some_and(|existing| !existing.is_empty())
            {
                continue;
            }
            if std::env::var_os(key).is_some_and(|existing| !existing.is_empty()) {
                continue;
            }
            // SAFETY: called once during startup, before worker threads that
            // read provider environment are spawned.
            unsafe { std::env::set_var(key, value) };
        }
        if let Some(command) = self
            .shell
            .command
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
        {
            // SAFETY: as above; the runtime reads this when a session starts.
            unsafe { std::env::set_var(borg_remote::SHELL_ENV, command) };
        }
        // `git.identity` travels the same way and is applied by the runtime to
        // the commands it spawns. Unset publishes nothing, which is what keeps
        // the default at "whatever git resolves for the user".
        if let Some(identity) = self
            .git
            .identity
            .as_deref()
            .map(str::trim)
            .filter(|identity| !identity.is_empty())
        {
            // SAFETY: as above; the runtime reads this when a session starts.
            unsafe { std::env::set_var(borg_remote::GIT_IDENTITY_ENV, identity) };
        }
        ConfiguredEnvGuard { previous }
    }

    pub(crate) fn autonomous_team_policy(
        &self,
        capabilities: &borg_remote::SessionCapabilities,
        provider: borg_remote::CodingProvider,
        session_id: uuid::Uuid,
    ) -> Option<borg_remote::TeamPolicy> {
        let preset = self.team.preset?;
        let effective = capabilities.effective();
        if !effective
            .active
            .contains(&borg_remote::SessionCapability::AutonomousTeam)
        {
            return None;
        }
        let worker_concurrency = self.subagent_concurrency_limit();
        let mut policy = preset.policy(
            session_id,
            session_id,
            session_id,
            std::iter::empty(),
            borg_remote::ProviderId(format!("{provider:?}").to_ascii_lowercase()),
        );
        policy.limits.max_concurrent_assignments = worker_concurrency;
        policy.limits.max_total_assignments = self.team.max_total_assignments.unwrap_or(u32::MAX);
        policy.limits.max_total_reports = self.team.max_total_reports.unwrap_or(u32::MAX);
        policy.limits.max_total_escalations = self.team.max_total_escalations.unwrap_or(u32::MAX);
        policy.specialists.max_specialists = self.team.max_specialists.unwrap_or(u32::MAX);
        policy.limits.per_role_concurrency = vec![borg_remote::RoleConcurrencyLimit {
            role: borg_remote::TeamRole::Worker,
            max_concurrent_assignments: worker_concurrency,
        }];
        policy.limits.budget.max_tokens = self.team.max_tokens;
        policy.limits.budget.max_cost_microusd = self.team.max_cost_microusd;
        policy.limits.budget.max_wall_time_ms = self.team.max_wall_time_ms;
        Some(policy)
    }

    pub(crate) fn subagent_concurrency_limit(&self) -> u32 {
        self.team
            .worker_concurrency
            .unwrap_or(borg_remote::DEFAULT_MAX_SUBAGENTS as u32)
    }

    pub(crate) fn expand_command(&self, line: &str) -> String {
        let Some(command) = line.strip_prefix('/') else {
            return line.to_string();
        };
        let split = command.find(char::is_whitespace).unwrap_or(command.len());
        let (name, suffix) = command.split_at(split);
        self.commands
            .aliases
            .get(name)
            .map(|target| format!("{target}{suffix}"))
            .unwrap_or_else(|| line.to_string())
    }

    pub(crate) fn external_mcp_servers(&self) -> Vec<borg_provider::mcp::ExternalMcpServer> {
        self.mcp
            .servers
            .iter()
            .filter(|(_, server)| server.enabled)
            .map(|(name, server)| borg_provider::mcp::ExternalMcpServer {
                name: name.clone(),
                command: server.command.clone(),
                args: server.args.clone(),
                env: server.env.clone(),
                allowed_tools: server.allowed_tools.clone(),
            })
            .collect()
    }
}

/// Replace `[models].fallback` with `next`, leaving every other key, comment
/// and table in the file alone.
///
/// `expected` is the chain the form was drawn from. If the file's chain has
/// moved on since, the edit is refused rather than overwriting what another
/// session (or the user's editor) just wrote.
pub(crate) fn save_model_fallback(
    path: &Path,
    expected: &[String],
    next: &[String],
) -> Result<AgentConfig> {
    use std::io::Write;
    use toml_edit::{DocumentMut, Item};

    let source = match fs::read_to_string(path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context("cannot read agent configuration"),
    };
    let mut config: AgentConfig =
        toml::from_str(&source).context("cannot edit invalid agent configuration")?;
    anyhow::ensure!(
        config.models.is_flat(),
        "This chain uses `chain:` includes or per-route tables. Edit `[models]` in the agent configuration by hand instead."
    );
    anyhow::ensure!(
        config.models.specs() == expected,
        "The fallback chain changed in another session. Reopen settings before saving."
    );
    let mut routes = Vec::with_capacity(next.len());
    for spec in next {
        let spec = spec.trim();
        anyhow::ensure!(
            !spec.starts_with("chain:"),
            "`chain:` includes are edited in the agent configuration, not here"
        );
        let route = borg_remote::ModelRoute::parse(spec)
            .with_context(|| format!("invalid model route `{spec}`"))?;
        anyhow::ensure!(
            !routes
                .iter()
                .any(|known: &borg_remote::ModelRoute| known.label() == route.label()),
            "`{}` is already in the chain",
            route.label()
        );
        routes.push(route);
    }
    config.models.fallback = next
        .iter()
        .map(|spec| RouteEntry::Spec(spec.trim().to_string()))
        .collect();
    config.validate()?;
    config.capabilities.model_fallback = config.models.resolve()?;

    let mut document = source.parse::<DocumentMut>()?;
    let models = document
        .entry("models")
        .or_insert(Item::Table(toml_edit::Table::new()));
    let table = models
        .as_table_like_mut()
        .context("`models` in the agent configuration is not a table")?;
    // Rewrite the array in place when there is one, so a hand-maintained
    // one-entry-per-line list keeps that shape instead of collapsing to one
    // long line. A missing array is created with the same layout.
    let existing = table.get("fallback").and_then(|item| item.as_array());
    let decor = existing
        .and_then(|array| array.iter().next())
        .map(|value| value.decor().clone());
    let trailing = existing.map(|array| array.trailing().to_owned());
    let trailing_comma = existing.is_some_and(|array| array.trailing_comma());
    let mut array = toml_edit::Array::new();
    for spec in next {
        let mut value = toml_edit::Value::from(spec.trim());
        if let Some(decor) = &decor {
            *value.decor_mut() = decor.clone();
        }
        array.push(value);
    }
    if let Some(trailing) = trailing {
        array.set_trailing(trailing);
        array.set_trailing_comma(trailing_comma);
    } else if !next.is_empty() {
        // A brand-new array is written one entry per line.
        array.set_trailing("\n");
        array.set_trailing_comma(true);
    }
    table.insert("fallback", toml_edit::value(array));

    let parent = path
        .parent()
        .context("agent configuration has no parent directory")?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(document.to_string().as_bytes())?;
    temporary.as_file().sync_all()?;
    let latest = fs::read_to_string(path).or_else(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Ok(String::new())
        } else {
            Err(error)
        }
    })?;
    anyhow::ensure!(
        latest == source,
        "Configuration changed while saving. Try again."
    );
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(config)
}

/// Apply one settings edit to the latest file, not the stale session snapshot.
/// Other providers, unknown keys and comments stay intact.
pub(crate) fn save_custom_provider(
    path: &Path,
    original: Option<&(String, ConfiguredProvider)>,
    next: Option<(&str, &ConfiguredProvider)>,
) -> Result<AgentConfig> {
    use std::io::Write;
    use toml_edit::{DocumentMut, Item};
    let source = match fs::read_to_string(path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context("cannot read agent configuration"),
    };
    let mut config: AgentConfig =
        toml::from_str(&source).context("cannot edit invalid agent configuration")?;
    if let Some((id, before)) = original {
        anyhow::ensure!(
            config.providers.get(id) == Some(before),
            "This provider changed in another session. Cancel and reopen it before saving."
        );
    }
    if let Some((id, _)) = next {
        anyhow::ensure!(
            original.is_some_and(|(old, _)| old == id) || !config.providers.contains_key(id),
            "A provider with this ID already exists. Choose another ID."
        );
    }
    let mut document = source.parse::<DocumentMut>()?;
    let mut entry = original
        .and_then(|(id, _)| {
            document
                .get("providers")
                .and_then(|providers| providers.get(id))
        })
        .cloned()
        .unwrap_or_else(|| Item::Table(toml_edit::Table::new()));
    if let Some((id, provider)) = next {
        let after = toml::to_string(provider)?.parse::<DocumentMut>()?;
        let before = original
            .map(|(_, old)| toml::to_string(old))
            .transpose()?
            .unwrap_or_default()
            .parse::<DocumentMut>()?;
        merge_provider_changes(
            &mut entry,
            &Item::Table(before.into_table()),
            &Item::Table(after.into_table()),
        );
        config.providers.insert(id.to_string(), provider.clone());
    }
    if let Some((old_id, _)) = original
        && next.is_none_or(|(id, _)| id != old_id)
    {
        config.providers.remove(old_id);
        if let Some(table) = document
            .get_mut("providers")
            .and_then(Item::as_table_like_mut)
        {
            table.remove(old_id);
        }
    }
    config.validate()?;
    config.capabilities.model_fallback = config.models.resolve()?;
    if let Some((id, _)) = next {
        document["providers"][id] = entry;
    }
    let parent = path
        .parent()
        .context("agent configuration has no parent directory")?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(document.to_string().as_bytes())?;
    temporary.as_file().sync_all()?;
    // Detect non-cooperating editors that wrote while the form was being saved.
    let latest = fs::read_to_string(path).or_else(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Ok(String::new())
        } else {
            Err(error)
        }
    })?;
    anyhow::ensure!(
        latest == source,
        "Configuration changed while saving. Try again."
    );
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(config)
}

fn merge_provider_changes(
    target: &mut toml_edit::Item,
    before: &toml_edit::Item,
    after: &toml_edit::Item,
) {
    if let (Some(target), Some(before), Some(after)) = (
        target.as_table_like_mut(),
        before.as_table_like(),
        after.as_table_like(),
    ) {
        for (key, value) in after.iter() {
            if let (Some(old), Some(current)) = (before.get(key), target.get_mut(key)) {
                merge_provider_changes(current, old, value);
            } else if !value.as_table_like().is_some_and(|table| table.is_empty())
                && !before.get(key).is_some_and(|old| {
                    old.as_table_like().is_none() && old.to_string() == value.to_string()
                })
            {
                target.insert(key, value.clone());
            }
        }
        for (key, _) in before.iter().filter(|(key, _)| !after.contains_key(key)) {
            target.remove(key);
        }
    } else if before.to_string() != after.to_string() {
        *target = after.clone();
    }
}

/// `borg config {path|init|edit|validate}`.
pub(crate) fn run_config(command: crate::cli::ConfigCommand) -> Result<()> {
    use crate::cli::ConfigCommand;
    let path = default_path().context("cannot locate a configuration directory for this user")?;
    match command {
        ConfigCommand::Path => println!("{}", path.display()),
        ConfigCommand::Init { force } => {
            if path.exists() && !force {
                anyhow::bail!(
                    "{} already exists; pass --force to replace it",
                    path.display()
                );
            }
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
            fs::write(&path, include_str!("../../../configs/agent.example.toml"))
                .with_context(|| format!("failed to write {}", path.display()))?;
            println!("Wrote {}", path.display());
        }
        ConfigCommand::Edit => {
            let editor = std::env::var_os("VISUAL")
                .or_else(|| std::env::var_os("EDITOR"))
                .filter(|value| !value.is_empty());
            let Some(editor) = editor else {
                anyhow::bail!(
                    "set $VISUAL or $EDITOR to open the configuration, or edit {} directly",
                    path.display()
                );
            };
            if !path.exists() {
                anyhow::bail!(
                    "{} does not exist yet; run `borg config init` first",
                    path.display()
                );
            }
            let status = std::process::Command::new(&editor)
                .arg(&path)
                .status()
                .with_context(|| format!("failed to start {}", editor.to_string_lossy()))?;
            anyhow::ensure!(status.success(), "editor exited with {status}");
            AgentConfig::load(Some(&path))?;
            println!("{} is valid", path.display());
        }
        ConfigCommand::Validate => {
            if !path.exists() {
                println!(
                    "{} does not exist; Borg is running with defaults (`borg config init` writes a starter)",
                    path.display()
                );
                return Ok(());
            }
            AgentConfig::load(Some(&path))?;
            println!("{} is valid", path.display());
        }
    }
    Ok(())
}

fn default_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .or_else(dirs::config_dir)
        .map(|root| root.join("borg").join("agent.toml"))
}

fn valid_alias(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_env_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && value.as_bytes()[0].is_ascii_alphabetic()
}

fn is_reserved_provider_id(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "codex"
            | "claude"
            | "anthropic"
            | "opencode"
            | "open-code"
            | "kimi"
            | "openrouter"
            | "open-router"
            | "openai-compatible"
            | "openai_compatible"
            | "open-ai-compatible"
            | "open-ai_compatible"
    )
}

fn format_configured_model_alias(provider_id: &str, model_id: &str) -> String {
    format!("{provider_id}/{model_id}")
}

fn chat_completions_endpoint(base_url: &str) -> String {
    let mut url = url::Url::parse(base_url.trim()).expect("validated provider base URL");
    let path = url.path().trim_end_matches('/');
    if !path.ends_with("/chat/completions") {
        url.set_path(&format!("{path}/chat/completions"));
    }
    url.to_string()
}

/// Split a `Name <email>` identity the way git spells it: the name is
/// everything before the last `<`, the address is inside the angle brackets.
fn parse_git_identity(identity: &str) -> Option<(&str, &str)> {
    let start = identity.rfind('<')?;
    let end = start + identity[start..].find('>')?;
    let name = identity[..start].trim();
    let email = identity[start + 1..end].trim();
    let plausible = !name.is_empty()
        && email.contains('@')
        && !email.contains(['<', '>', ' '])
        && !email.starts_with('@')
        && !email.ends_with('@');
    plausible.then_some((name, email))
}

fn valid_allowed_tool(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    static LOCAL_ENV_TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    struct LocalEnvReset {
        previous: Vec<(&'static str, Option<OsString>)>,
    }

    impl LocalEnvReset {
        fn new() -> Self {
            let previous = LOCAL_PROVIDER_ENV_KEYS
                .into_iter()
                .map(|key| (key, std::env::var_os(key)))
                .collect::<Vec<_>>();
            for key in LOCAL_PROVIDER_ENV_KEYS {
                // SAFETY: this test holds the process-local environment lock.
                unsafe { std::env::remove_var(key) };
            }
            Self { previous }
        }
    }

    impl Drop for LocalEnvReset {
        fn drop(&mut self) {
            for (key, value) in &self.previous {
                // SAFETY: this test holds the process-local environment lock.
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    #[test]
    fn local_block_configures_an_openai_compatible_endpoint() {
        let config: AgentConfig = toml::from_str(
            r#"
[local]
base_url = "http://127.0.0.1:11434/v1"
model = "qwen3.6:35b-a3b"
context_window_tokens = 32768
"#,
        )
        .expect("local block parses");
        config.validate().expect("local block is valid");
        assert_eq!(
            config.local.base_url.as_deref(),
            Some("http://127.0.0.1:11434/v1")
        );
        assert_eq!(config.local.model.as_deref(), Some("qwen3.6:35b-a3b"));
        assert_eq!(config.local.context_window_tokens, Some(32768));
    }

    #[test]
    fn local_defaults_stay_empty_so_hosted_providers_are_untouched() {
        let config = AgentConfig::default();
        config.validate().expect("empty config is valid");
        assert_eq!(config.local, LocalProviderConfig::default());
        assert!(config.local.model.is_none());
    }

    #[test]
    fn local_provider_environment_is_scoped_across_config_switches() {
        let _lock = LOCAL_ENV_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap();
        let _reset = LocalEnvReset::new();
        let first: AgentConfig = toml::from_str(
            "[local]\nbase_url='http://127.0.0.1:8000/v1'\nmodel='first'\napi_key='first-key'\ncontext_window_tokens=8192\n",
        )
        .unwrap();
        let second: AgentConfig = toml::from_str(
            "[local]\nbase_url='http://127.0.0.1:9000/v1'\nmodel='second'\napi_key='second-key'\ncontext_window_tokens=16384\n",
        )
        .unwrap();

        {
            let _guard = first.apply_local_provider_env();
            assert_eq!(
                std::env::var("BORG_OPENAI_COMPATIBLE_BASE_URL").unwrap(),
                "http://127.0.0.1:8000/v1"
            );
            assert_eq!(
                std::env::var("BORG_OPENAI_COMPATIBLE_MODEL").unwrap(),
                "first"
            );
        }
        assert!(std::env::var_os("BORG_OPENAI_COMPATIBLE_BASE_URL").is_none());

        {
            let _guard = second.apply_local_provider_env();
            assert_eq!(
                std::env::var("BORG_OPENAI_COMPATIBLE_BASE_URL").unwrap(),
                "http://127.0.0.1:9000/v1"
            );
            assert_eq!(
                std::env::var("BORG_OPENAI_COMPATIBLE_MODEL").unwrap(),
                "second"
            );
        }
        assert!(std::env::var_os("BORG_OPENAI_COMPATIBLE_MODEL").is_none());
    }

    /// A budget that parses but never reaches the resolver leaves the session
    /// on the 15%/10% defaults while the config file says otherwise, and
    /// nothing reports it: the operator sees a setting Borg accepted and
    /// silently did not apply. A parse-only assertion cannot see that -- it
    /// passes whether or not the policy is ever threaded into the settings a
    /// turn actually runs on. So this drives the payload a native turn
    /// receives and asserts the compaction decision itself moves.
    #[test]
    fn a_configured_budget_moves_the_real_compaction_decision() {
        use borg_core::compaction::EffectiveCompactionBudget;

        const WINDOW: u64 = 1_000_000;

        let config: AgentConfig = toml::from_str(
            r#"
[compaction.budgets."claude/claude-opus-5"]
reserve_tokens = 40000
keep_recent_tokens = 250000
"#,
        )
        .expect("budgets parse");
        config.validate().expect("budget is valid");

        let settings = config
            .local_agent_settings()
            .expect("settings carry the policy");
        let tuned = settings
            .compaction
            .resolve("claude", "claude-opus-5", WINDOW);
        let defaults = EffectiveCompactionBudget::defaults_for_window(WINDOW);

        // 15% of a 1M window holds back 150k tokens from every turn, which is
        // the number this feature exists to let one model change.
        assert_eq!(defaults.reserve_tokens, 150_000);
        assert_eq!(tuned.reserve_tokens, 40_000);

        // The decision, not the number: at 860k used there is 140k of headroom
        // left, which trips the default reserve and must not trip this one.
        assert!(defaults.should_compact(860_000));
        assert!(!tuned.should_compact(860_000));
        assert!(tuned.should_compact(960_000));

        // The tail restored after the summary is the operator's, not 10%.
        assert_eq!(defaults.keep_recent_tokens, 100_000);
        assert_eq!(tuned.keep_recent_tokens, 250_000);

        // A model with no entry keeps the behavior it always had.
        let untouched = settings
            .compaction
            .resolve("claude", "claude-sonnet-5", WINDOW);
        assert_eq!(untouched.reserve_tokens, defaults.reserve_tokens);
        assert_eq!(untouched.keep_recent_tokens, defaults.keep_recent_tokens);
    }

    /// ACP deliberately runs a session on default capabilities. The tempting
    /// cleanup is to make the narrow builder delegate to the full one: it
    /// compiles, it reads like deduplication, and it quietly hands every ACP
    /// session the approval reviewer and the configured gateways -- endpoints
    /// and credentials included -- out of the operator's
    /// file. Nothing about that failure is visible in a diff. So this pins the
    /// narrowness itself: the two context numbers cross, and nothing else does.
    #[test]
    fn context_settings_carry_the_budget_and_leave_capabilities_alone() {
        let config: AgentConfig = toml::from_str(
            r#"
[approvals]
reviewer_model = "openai/gpt-5-mini"

[warming]
mode = "idle"

[compaction.budgets."claude/claude-opus-5"]
reserve_tokens = 40000

[providers.acme]
base_url = "https://acme.example/v1"

[providers.acme.models.fast]
"#,
        )
        .expect("config parses");
        config.validate().expect("config is valid");

        let defaults = borg_remote::LocalAgentSettings::default();
        let narrow = config
            .native_context_settings()
            .expect("narrow settings build");

        // The two that are supposed to cross.
        assert_eq!(narrow.warming, CacheWarmingMode::Idle);
        assert_eq!(
            narrow
                .compaction
                .resolve("claude", "claude-opus-5", 1_000_000)
                .reserve_tokens,
            40_000
        );

        // Everything an ACP session had already decided stays where it was.
        assert_eq!(
            narrow.approval_reviewer_model,
            defaults.approval_reviewer_model
        );
        assert_eq!(
            narrow.approval_reviewer_effort,
            defaults.approval_reviewer_effort
        );
        assert!(narrow.configured_model_gateways.is_empty());

        // The full builder does carry them, so the narrowing is a decision and
        // not an accident of a config that happened to be empty.
        let full = config.local_agent_settings().expect("full settings build");
        assert_eq!(
            full.approval_reviewer_model.as_deref(),
            Some("openai/gpt-5-mini")
        );
        assert!(full.configured_model_gateways.contains_key("acme/fast"));
    }

    /// `[warming] mode` has to arrive in the payload the harness reads, or the
    /// documented default silently becomes whatever the harness hardcodes.
    #[test]
    fn warming_mode_reaches_the_settings_a_turn_runs_on() {
        let default_settings = AgentConfig::default()
            .local_agent_settings()
            .expect("default settings build");
        assert_eq!(default_settings.warming, CacheWarmingMode::Streaming);

        let config: AgentConfig = toml::from_str(
            "[warming]
mode = \"idle\"
",
        )
        .expect("warming parses");
        let settings = config
            .local_agent_settings()
            .expect("settings carry the mode");
        assert_eq!(settings.warming, CacheWarmingMode::Idle);
    }

    /// The precedence the interpreter is chosen with: an explicit setting,
    /// then the per-process override, then the default chain. A setting must
    /// beat the user's own `BORG_AGENT_SHELL`, and an unset setting must leave
    /// that variable exactly where the user put it.
    #[test]
    fn a_configured_shell_outranks_the_environment_override() {
        let _lock = LOCAL_ENV_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let previous = std::env::var_os(borg_remote::SHELL_ENV);
        // SAFETY: the test holds the process-local environment lock.
        unsafe { std::env::set_var(borg_remote::SHELL_ENV, "sh") };

        let inherited: AgentConfig =
            toml::from_str("[capabilities]\nsubagents = false\n").expect("config parses");
        let guard = inherited.apply_local_provider_env();
        assert_eq!(std::env::var(borg_remote::SHELL_ENV).unwrap(), "sh");
        drop(guard);

        let command = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let configured: AgentConfig =
            toml::from_str(&format!("[shell]\ncommand = {command:?}\n")).expect("config parses");
        configured.validate().expect("an installed shell is valid");
        let guard = configured.apply_local_provider_env();
        assert_eq!(std::env::var(borg_remote::SHELL_ENV).unwrap(), command);
        // Ending the session puts the operator's own value back.
        drop(guard);
        assert_eq!(std::env::var(borg_remote::SHELL_ENV).unwrap(), "sh");

        // SAFETY: as above.
        unsafe {
            match previous {
                Some(value) => std::env::set_var(borg_remote::SHELL_ENV, value),
                None => std::env::remove_var(borg_remote::SHELL_ENV),
            }
        }
    }

    /// The default is that Borg overrides nothing: a session with no
    /// `git.identity` publishes no identity, so git resolves the user's own
    /// configuration, and a session that sets one publishes exactly it.
    #[test]
    fn an_unset_git_identity_publishes_nothing() {
        let _lock = LOCAL_ENV_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let previous = std::env::var_os(borg_remote::GIT_IDENTITY_ENV);
        // SAFETY: the test holds the process-local environment lock.
        unsafe { std::env::remove_var(borg_remote::GIT_IDENTITY_ENV) };

        let inherited = AgentConfig::default();
        inherited.validate().expect("the default is valid");
        let guard = inherited.apply_local_provider_env();
        assert!(std::env::var_os(borg_remote::GIT_IDENTITY_ENV).is_none());
        drop(guard);

        let configured: AgentConfig =
            toml::from_str("[git]\nidentity = \"Borg Agent <agent@borg.local>\"\n")
                .expect("config parses");
        configured.validate().expect("an identity is valid");
        let guard = configured.apply_local_provider_env();
        assert_eq!(
            std::env::var(borg_remote::GIT_IDENTITY_ENV).unwrap(),
            "Borg Agent <agent@borg.local>"
        );
        drop(guard);
        assert!(std::env::var_os(borg_remote::GIT_IDENTITY_ENV).is_none());

        // SAFETY: as above.
        unsafe {
            match previous {
                Some(value) => std::env::set_var(borg_remote::GIT_IDENTITY_ENV, value),
                None => std::env::remove_var(borg_remote::GIT_IDENTITY_ENV),
            }
        }
    }

    /// An identity git could not use would mark every agent commit with a name
    /// the operator did not write, so it is refused where the message can name
    /// the setting.
    #[test]
    fn a_malformed_git_identity_is_refused_at_load() {
        for value in [
            "Borg Agent",
            "Borg Agent <agent@borg.local",
            "<agent@borg.local>",
            "Borg Agent <agent@>",
            "Borg Agent <borg.local>",
        ] {
            let config: AgentConfig =
                toml::from_str(&format!("[git]\nidentity = {value:?}\n")).expect("config parses");
            let error = config
                .validate()
                .expect_err("a malformed identity is rejected");
            assert!(
                error.to_string().contains("git.identity"),
                "unexpected error for {value}: {error}"
            );
        }
        assert_eq!(
            parse_git_identity("Borg Agent <agent@borg.local>"),
            Some(("Borg Agent", "agent@borg.local"))
        );
    }

    /// A shell that is not installed is refused at load: the alternative is a
    /// setting Borg accepts and then quietly does not apply.
    #[test]
    fn an_uninstalled_shell_command_is_refused_at_load() {
        let config: AgentConfig = toml::from_str("[shell]\ncommand = \"definitely-not-a-shell\"\n")
            .expect("config parses");
        let error = config
            .validate()
            .expect_err("an uninstalled shell is rejected");
        assert!(
            error.to_string().contains("shell.command"),
            "unexpected error: {error}"
        );
    }

    /// agent.toml is not solely this CLI s file: a sibling product writes its
    /// own sections and keys into it. Loading has to tolerate them, because
    /// refusing would strand a session on a file another product wrote, while
    /// still applying the settings this CLI does understand.
    #[test]
    fn another_product_sections_and_keys_do_not_stop_a_session() {
        let directory = tempfile::tempdir().expect("config directory");
        let path = directory.path().join("agent.toml");
        fs::write(
            &path,
            r#"[sibling-product]
endpoint = "https://example.invalid"
retain_days = 30

[memory]
recall = true

[capabilities]
subagents = false
sibling_flag = "theirs"

[warming]
mode = "idle"
"#,
        )
        .expect("config file");
        let config = AgentConfig::load(Some(&path)).expect("another product sections load");
        assert!(!config.capabilities.subagents);
        assert_eq!(config.warming.mode, CacheWarmingMode::Idle);
    }

    #[test]
    fn no_shell_setting_leaves_the_default_chain_in_charge() {
        assert!(AgentConfig::default().shell.command.is_none());
        AgentConfig::default()
            .validate()
            .expect("the default is valid");
    }

    #[test]
    fn local_base_url_must_be_an_http_endpoint() {
        let config: AgentConfig =
            toml::from_str("[local]\nbase_url = \"127.0.0.1:11434\"\n").expect("parses");
        let error = config.validate().expect_err("scheme is required");
        assert!(
            error.to_string().contains("http://"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn local_context_window_must_be_positive() {
        let config: AgentConfig =
            toml::from_str("[local]\ncontext_window_tokens = 0\n").expect("parses");
        config
            .validate()
            .expect_err("zero context window is rejected");
    }

    #[test]
    fn local_server_config_parses_with_discovery_seam() {
        let config: AgentConfig = toml::from_str(
            r#"
[local]
model_path = "models/qwen.gguf"
model_dirs = ["models", "/mnt/gguf"]
include_ollama_store = true
include_hf_cache = true
server_bin = "/usr/lib/ollama/llama-server"
host = "127.0.0.1"
port = 8123
auto_start = true
ctx_size = 32768
jinja = true
reasoning_format = "deepseek"
"#,
        )
        .expect("server config parses");
        config.validate().expect("server config is valid");
        assert_eq!(config.local.port, Some(8123));
        assert_eq!(config.local.ctx_size, Some(32768));
        assert!(config.local.include_ollama_store);
        assert!(config.local.include_hf_cache);
    }

    #[test]
    fn local_server_rejects_zero_port() {
        let config: AgentConfig =
            toml::from_str("[local]\nport = 0\n").expect("port parses as u16");
        config
            .validate()
            .expect_err("zero port must not be accepted");
    }

    #[test]
    fn personal_prompt_reaches_local_turn_settings() {
        let config: AgentConfig =
            toml::from_str("[prompt]\nappend = 'Inspect ~/agent for harness bugs.'\n").unwrap();
        config.validate().unwrap();
        assert_eq!(
            config.local_agent_settings().unwrap().prompt_append,
            "Inspect ~/agent for harness bugs."
        );
        assert!(
            borg_remote::SessionCapabilities::from(&config.capabilities)
                .system_prompt_appendix
                .is_none()
        );
    }

    #[test]
    fn aliases_preserve_user_arguments() {
        let config = AgentConfig {
            commands: CommandConfig {
                aliases: BTreeMap::from([("quick".into(), "/fast on".into())]),
            },
            ..AgentConfig::default()
        };
        assert_eq!(config.expand_command("/quick"), "/fast on");
        assert_eq!(config.expand_command("/quick extra"), "/fast on extra");
        assert_eq!(config.expand_command("quick"), "quick");
    }

    #[test]
    fn checked_in_example_matches_the_typed_config() {
        let config: AgentConfig =
            toml::from_str(include_str!("../../../configs/agent.example.toml")).unwrap();
        config.validate().unwrap();
        assert_eq!(config.expand_command("/quick"), "/fast on");
        assert!(config.capabilities.auto_resume_usage_limits);
    }

    #[test]
    fn watcher_yield_is_enabled_by_default_and_can_be_disabled() {
        assert!(AgentConfig::default().capabilities.watcher_yield);
        let configured: AgentConfig =
            toml::from_str("[capabilities]\nwatcher_yield = false\n").unwrap();
        assert!(!borg_remote::SessionCapabilities::from(&configured.capabilities).watcher_yield);
    }

    #[test]
    fn steer_reply_prompt_is_a_provider_and_model_allowlist() {
        use borg_remote::CodingProvider;
        let config: AgentConfig = toml::from_str("").unwrap();
        assert_eq!(
            config.capabilities.steer_reply_prompt.0,
            ["claude-fable-5-1", "claude-fable-5-2"]
        );
        let capabilities = borg_remote::SessionCapabilities::from(&config.capabilities);
        assert!(capabilities.frames_steers_for(CodingProvider::Claude, Some("claude-fable-5-1")));
        assert!(capabilities.frames_steers_for(CodingProvider::Claude, Some("claude-fable-5-2")));
        assert!(!capabilities.frames_steers_for(CodingProvider::Claude, Some("claude-opus-5")));
        assert!(!capabilities.frames_steers_for(CodingProvider::Claude, None));
        assert!(!capabilities.frames_steers_for(CodingProvider::Codex, Some("gpt-6-astra")));
        let config: AgentConfig =
            toml::from_str("[capabilities]\nsteer_reply_prompt = false\n").unwrap();
        assert!(config.capabilities.steer_reply_prompt.0.is_empty());
        let config: AgentConfig =
            toml::from_str("[capabilities]\nsteer_reply_prompt = true\n").unwrap();
        assert_eq!(
            config.capabilities.steer_reply_prompt.0,
            ["claude-fable-5-1", "claude-fable-5-2"]
        );
        let config: AgentConfig =
            toml::from_str("[capabilities]\nsteer_reply_prompt = [\"codex\"]\n").unwrap();
        let capabilities = borg_remote::SessionCapabilities::from(&config.capabilities);
        assert!(capabilities.frames_steers_for(CodingProvider::Codex, Some("gpt-6-astra")));
        assert!(!capabilities.frames_steers_for(CodingProvider::Claude, Some("claude-fable-5-1")));
        assert!(
            toml::from_str::<AgentConfig>(
                "[capabilities]\nsteer_reply_prompt = [\"not a model\"]\n"
            )
            .is_err()
        );
    }

    #[test]
    fn usage_limit_auto_resume_can_be_disabled() {
        let config: AgentConfig =
            toml::from_str("[capabilities]\nauto_resume_usage_limits = false\n").unwrap();
        assert!(!config.capabilities.auto_resume_usage_limits);
        assert!(
            !borg_remote::SessionCapabilities::from(&config.capabilities).auto_resume_usage_limits
        );
    }

    #[test]
    fn paused_goal_resume_on_message_is_opt_in() {
        let config: AgentConfig = toml::from_str("[capabilities]\n").unwrap();
        assert!(!config.capabilities.resume_paused_goal_on_message);
        assert!(
            !borg_remote::SessionCapabilities::from(&config.capabilities)
                .resume_paused_goal_on_message
        );
        let opted_in: AgentConfig =
            toml::from_str("[capabilities]\nresume_paused_goal_on_message = true\n").unwrap();
        assert!(opted_in.capabilities.resume_paused_goal_on_message);
        assert!(
            borg_remote::SessionCapabilities::from(&opted_in.capabilities)
                .resume_paused_goal_on_message
        );
    }

    #[test]
    fn disabling_parent_capabilities_cascades_without_extra_config() {
        let config: AgentConfig =
            toml::from_str("[capabilities]\nmultiplayer = false\nsubagents = false\n").unwrap();
        config.validate().expect("valid parent-only disablement");
        let effective = borg_remote::SessionCapabilities::from(&config.capabilities).effective();
        assert!(
            effective
                .inactive
                .iter()
                .any(|item| item.capability == borg_remote::SessionCapability::SharedWork)
        );
        assert!(
            effective
                .inactive
                .iter()
                .any(|item| item.capability == borg_remote::SessionCapability::AutonomousTeam)
        );
    }

    #[test]
    fn capabilities_default_to_full_runtime() {
        let config: AgentConfig = toml::from_str("").unwrap();
        assert!(config.capabilities.multiplayer);
        assert!(config.capabilities.subagents);
        assert!(config.capabilities.autonomous_team);
        assert!(!config.extensions.allow_project_mcp);
        assert_eq!(config.extensions.default_access, ExtensionAccess::Trusted);
        assert_eq!(config.extensions.project_access, ExtensionAccess::Sandboxed);
        assert_eq!(config.extensions.native_access, NativeAccessPolicy::Prompt);
    }

    /// Borg has one tool surface. A file written while `harness` (or its
    /// older `tool_mode` spelling) chose between surfaces must still load.
    #[test]
    fn retired_harness_settings_still_load() {
        for setting in ["harness = \"native\"", "tool_mode = \"both\""] {
            let config: AgentConfig = toml::from_str(&format!("[capabilities]\n{setting}\n"))
                .unwrap_or_else(|error| panic!("{setting}: {error}"));
            config
                .validate()
                .expect("a retired setting is not an error");
            assert!(config.capabilities.subagents);
        }
    }

    #[test]
    fn project_extension_trust_is_user_controlled() {
        let config: AgentConfig = toml::from_str(
            r#"
            [extensions]
            allow_project_mcp = true
            "#,
        )
        .unwrap();
        assert!(config.extensions.allow_project_mcp);
    }

    #[test]
    fn extension_access_policy_can_be_made_prompt_free() {
        let config: AgentConfig = toml::from_str(
            r#"
            [extensions]
            default_access = "native"
            project_access = "native"
            native_access = "allow"
            "#,
        )
        .unwrap();
        assert_eq!(config.extensions.default_access, ExtensionAccess::Native);
        assert_eq!(config.extensions.project_access, ExtensionAccess::Native);
        assert_eq!(config.extensions.native_access, NativeAccessPolicy::Allow);
    }

    #[test]
    fn team_policy_is_opt_in_and_uses_the_existing_preset_limits() {
        let disabled: AgentConfig = toml::from_str("").unwrap();
        assert_eq!(
            disabled.subagent_concurrency_limit(),
            borg_remote::DEFAULT_MAX_SUBAGENTS as u32
        );
        assert!(
            disabled
                .autonomous_team_policy(
                    &borg_remote::SessionCapabilities::from(&disabled.capabilities),
                    borg_remote::CodingProvider::Codex,
                    uuid::Uuid::nil(),
                )
                .is_none()
        );

        let config: AgentConfig = toml::from_str(
            r#"
            [team]
            preset = "xhigh_director_low_workers"
            worker_concurrency = 2
            max_tokens = 5000
            max_cost_microusd = 120000
            max_wall_time_ms = 30000
            "#,
        )
        .unwrap();
        config.validate().unwrap();
        let policy = config
            .autonomous_team_policy(
                &borg_remote::SessionCapabilities::from(&config.capabilities),
                borg_remote::CodingProvider::Codex,
                uuid::Uuid::nil(),
            )
            .expect("opt-in policy");
        assert_eq!(policy.limits.max_concurrent_assignments, 2);
        assert_eq!(policy.limits.max_total_assignments, u32::MAX);
        assert_eq!(policy.limits.max_total_reports, u32::MAX);
        assert_eq!(policy.limits.max_total_escalations, u32::MAX);
        assert_eq!(policy.specialists.max_specialists, u32::MAX);
        assert_eq!(policy.limits.budget.max_tokens, Some(5000));
        assert_eq!(policy.limits.budget.max_cost_microusd, Some(120000));
        assert_eq!(policy.limits.budget.max_wall_time_ms, Some(30000));
        assert_eq!(
            policy.topology.members[0]
                .profile
                .reasoning_effort
                .as_deref(),
            Some("xhigh")
        );
    }

    #[test]
    fn manual_team_concurrency_can_be_lowered_without_enabling_a_preset() {
        let config: AgentConfig = toml::from_str(
            r#"
            [team]
            worker_concurrency = 4
            "#,
        )
        .unwrap();

        config.validate().unwrap();
        assert_eq!(config.subagent_concurrency_limit(), 4);
        assert!(config.team.preset.is_none());

        let invalid: AgentConfig = toml::from_str(
            r#"
            [team]
            worker_concurrency = 0
            "#,
        )
        .unwrap();
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn team_policy_stays_off_when_autonomous_team_is_not_effective() {
        let config: AgentConfig = toml::from_str(
            r#"
            [capabilities]
            autonomous_team = false

            [team]
            preset = "xhigh_director_low_workers"
            "#,
        )
        .unwrap();
        assert!(
            config
                .autonomous_team_policy(
                    &borg_remote::SessionCapabilities::from(&config.capabilities),
                    borg_remote::CodingProvider::Codex,
                    uuid::Uuid::nil(),
                )
                .is_none()
        );
    }

    #[test]
    fn partial_keybinding_tables_keep_unspecified_defaults() {
        let config: AgentConfig = toml::from_str(
            r#"
            [keybindings]
            send = ["ctrl+s"]
            "#,
        )
        .expect("config");
        config.validate().expect("valid config");
        assert_eq!(config.keybindings.send, ["ctrl+s"]);
        assert_eq!(config.keybindings.queue, ["tab"]);
        assert_eq!(config.keybindings.interrupt, ["esc"]);
    }

    #[test]
    fn enabled_mcp_servers_become_provider_neutral_tool_extensions() {
        let config: AgentConfig = toml::from_str(
            r#"
            [mcp.servers.docs]
            command = "docs-mcp"
            args = ["--stdio"]
            allowed_tools = ["search"]

            [mcp.servers.disabled]
            enabled = false
            "#,
        )
        .expect("config");
        config.validate().expect("valid config");

        let servers = config.external_mcp_servers();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "docs");
        assert_eq!(servers[0].command, "docs-mcp");
        assert_eq!(servers[0].args, ["--stdio"]);
        assert_eq!(servers[0].allowed_tools, ["search"]);
    }

    #[test]
    fn provider_settings_save_preserves_other_edits_and_rejects_stale_forms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        let source = r#"# keep this operator note
[prompt]
append = "keep these instructions"
[providers.work]
base_url = "http://localhost:9000/v1"
api_key = "private-test-key"
future_option = "keep me"
[providers.work.models.demo]
context_window_tokens = 8192
body = { temperature = 0.2 }
"#;
        fs::write(&path, source).unwrap();
        let initial = AgentConfig::load(Some(&path)).unwrap();
        let original = ("work".to_string(), initial.providers["work"].clone());
        let mut edited = original.1.clone();
        edited.base_url = "http://localhost:9100/v1?region=local".into();
        edited.models.get_mut("demo").unwrap().max_output_tokens = Some(1024);
        edited.models.get_mut("demo").unwrap().body.insert(
            "routing".into(),
            toml::Value::Table(
                [("region".to_string(), toml::Value::String("local".into()))]
                    .into_iter()
                    .collect(),
            ),
        );
        let with_other_edit =
            source.replace("keep these instructions", "edited by another session");
        fs::write(&path, &with_other_edit).unwrap();
        let saved = save_custom_provider(&path, Some(&original), Some(("work", &edited))).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep this operator note"));
        assert!(text.contains("future_option = \"keep me\""));
        assert_eq!(saved.prompt.append, "edited by another session");
        assert_eq!(saved.providers["work"], edited);
        assert_eq!(
            AgentConfig::load(Some(&path)).unwrap().providers["work"],
            edited,
            "saved source: {text}"
        );
        assert!(
            saved.configured_model_gateways()["work/demo"]
                .endpoint
                .ends_with("/v1/chat/completions?region=local")
        );
        assert!(save_custom_provider(&path, Some(&original), Some(("work", &edited))).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        let current = ("work".to_string(), edited.clone());
        edited.base_url = "not a URL".into();
        assert!(save_custom_provider(&path, Some(&current), Some(("work", &edited))).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        save_custom_provider(&path, Some(&current), None).unwrap();
        assert!(
            !fs::read_to_string(&path)
                .unwrap()
                .contains("private-test-key")
        );
        let added = save_custom_provider(&path, None, Some(("another", &current.1))).unwrap();
        assert!(added.providers.contains_key("another"));
        let previous = ("another".to_string(), current.1.clone());
        let renamed =
            save_custom_provider(&path, Some(&previous), Some(("renamed", &current.1))).unwrap();
        assert!(!renamed.providers.contains_key("another"));
        assert!(renamed.providers.contains_key("renamed"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[test]
    fn configured_provider_models_keep_qualified_alias_and_raw_wire_id() {
        let config: AgentConfig = toml::from_str(
            r#"
            [providers.groq]
            name = "Groq"
            base_url = "https://api.groq.com/openai/v1"
            api_key_env = "GROQ_API_KEY"

            [providers.groq.models."openai/gpt-oss-120b"]
            name = "GPT-OSS 120B"
            context_window_tokens = 131072
            max_output_tokens = 32768

            [providers.groq.models."openai/gpt-oss-120b".variants.high]
            body = { reasoning_effort = "high" }
            "#,
        )
        .expect("configured provider parses");
        config.validate().expect("configured provider is valid");

        let alias = "groq/openai/gpt-oss-120b";
        assert!(config.has_configured_model(alias));
        let entries = config.configured_model_entries();
        assert_eq!(entries[0].id, alias);
        assert!(entries[0].label.contains("GPT-OSS 120B"));
        let gateway = config
            .configured_model_gateways()
            .remove(alias)
            .expect("gateway");
        assert_eq!(
            gateway.endpoint,
            "https://api.groq.com/openai/v1/chat/completions"
        );
        assert_eq!(gateway.model.as_deref(), Some("openai/gpt-oss-120b"));
        assert_eq!(gateway.context_window_tokens, Some(131072));
        assert_eq!(gateway.max_output_tokens, Some(32768));
        assert_eq!(gateway.variant_bodies["high"]["reasoning_effort"], "high");
    }

    #[test]
    fn mistral_vibe_gateway_cannot_be_redirected_or_given_a_generic_key() {
        let source = r#"
            [providers.mistral-vibe]
            protocol = "mistral-vibe"
            [providers.mistral-vibe.models.mistral-vibe-cli-latest]
            context_window_tokens = 262144
        "#;
        let config: AgentConfig = toml::from_str(source).unwrap();
        config.validate().unwrap();
        let gateway = &config.configured_model_gateways()["mistral-vibe/mistral-vibe-cli-latest"];
        assert!(gateway.mistral_vibe);
        assert_eq!(gateway.endpoint, MISTRAL_VIBE_ENDPOINT);
        assert_eq!(gateway.model.as_deref(), Some(MISTRAL_VIBE_MODEL));
        for option in [
            "base_url = 'https://example.test'",
            "api_key_env = 'MISTRAL_API_KEY'",
        ] {
            let invalid = source.replace(
                "[providers.mistral-vibe.models.mistral-vibe-cli-latest]",
                &format!("{option}\n[providers.mistral-vibe.models.mistral-vibe-cli-latest]"),
            );
            assert!(
                toml::from_str::<AgentConfig>(&invalid)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
    }

    #[test]
    fn configured_provider_environment_key_overrides_inline_key() {
        let _lock = LOCAL_ENV_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap();
        let previous = std::env::var_os("BORG_TEST_PROVIDER_KEY");
        // SAFETY: this test holds the process-local environment lock.
        unsafe { std::env::set_var("BORG_TEST_PROVIDER_KEY", "environment-key") };
        let config: AgentConfig = toml::from_str(
            r#"
            [providers.example]
            base_url = "http://127.0.0.1:9000/v1"
            api_key = "inline-key"
            api_key_env = "BORG_TEST_PROVIDER_KEY"
            [providers.example.models.demo]
            "#,
        )
        .expect("configured provider parses");
        config.validate().expect("configured provider is valid");
        let gateway = config
            .configured_model_gateways()
            .remove("example/demo")
            .expect("gateway");
        assert_eq!(gateway.bearer_token, "environment-key");
        // SAFETY: restore the process-local environment snapshot.
        unsafe {
            match previous {
                Some(value) => std::env::set_var("BORG_TEST_PROVIDER_KEY", value),
                None => std::env::remove_var("BORG_TEST_PROVIDER_KEY"),
            }
        }
    }

    #[test]
    fn built_in_provider_ids_are_reserved_for_named_routes() {
        let config: AgentConfig = toml::from_str(
            r#"
            [providers.openrouter]
            base_url = "https://example.test/v1"
            [providers.openrouter.models.auto]
            "#,
        )
        .expect("configured provider parses");
        assert!(config.validate().is_err());
    }

    #[test]
    fn model_chains_compose_and_reject_cycles() {
        let config: AgentConfig = toml::from_str(
            r#"
[models]
fallback = ["claude-opus-5-5@max", "chain:subscriptions", "opencode-go/deepseek-v4.1"]

[models.chains]
subscriptions = ["gpt-6-sol@xhigh", "chain:paid", "claude-opus-5-5@max"]
paid = [{ route = "anthropic/claude-opus-5-5", allow_api_billing = true }]
"#,
        )
        .expect("config parses");
        let routes = config.models.resolve().expect("chain resolves");
        let labels = routes.iter().map(|route| route.label()).collect::<Vec<_>>();
        assert_eq!(
            labels,
            [
                "claude-opus-5-5@max",
                "gpt-6-sol@xhigh",
                "anthropic/claude-opus-5-5",
                "opencode-go/deepseek-v4.1"
            ]
        );
        assert_eq!(routes[2].provider, borg_remote::CodingProvider::Anthropic);
        assert!(routes[2].allow_api_billing);
        assert!(!routes[0].allow_api_billing);

        let cyclic: AgentConfig = toml::from_str(
            "[models]\nfallback = [\"chain:a\"]\n[models.chains]\na = [\"chain:a\"]\n",
        )
        .expect("config parses");
        assert!(cyclic.models.resolve().is_err());
    }

    // The settings form rewrites one array in a file the user also edits by
    // hand: everything else in that file has to survive, and a chain that
    // changed underneath the form must not be overwritten.
    #[test]
    fn saving_the_fallback_chain_keeps_the_rest_of_the_file() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("agent.toml");
        std::fs::write(
            &path,
            "# my settings\n[models]\nfallback = [\n    \"claude-opus-5-5@max\",\n]\n\n[presentation]\nui_language = \"en\"\n",
        )
        .unwrap();
        let config = save_model_fallback(
            &path,
            &["claude-opus-5-5@max".to_string()],
            &["gpt-6-sol@xhigh".to_string()],
        )
        .expect("chain saves");
        assert_eq!(config.models.specs(), ["gpt-6-sol@xhigh"]);
        assert_eq!(
            config.capabilities.model_fallback[0].provider,
            borg_remote::CodingProvider::Codex
        );
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("# my settings"), "{written}");
        // A one-entry-per-line chain keeps that shape for the person who
        // maintains the file by hand.
        assert!(
            written.contains("fallback = [\n    \"gpt-6-sol@xhigh\",\n]"),
            "{written}"
        );
        assert!(written.contains("gpt-6-sol@xhigh"), "{written}");
        assert!(written.contains("ui_language"), "{written}");
        assert!(!written.contains("claude-opus-5-5@max"), "{written}");
        assert_eq!(
            AgentConfig::load(Some(&path)).unwrap().models.specs(),
            ["gpt-6-sol@xhigh"]
        );

        // A stale form must not land on top of a chain another session wrote.
        let error = save_model_fallback(
            &path,
            &["claude-opus-5-5@max".to_string()],
            &["gpt-6-sol@xhigh".to_string()],
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("changed in another session"),
            "{error}"
        );
    }

    // Includes and per-route tables carry intent a flat list cannot express, so
    // the form refuses them instead of flattening them away.
    #[test]
    fn a_chain_with_includes_is_not_edited_by_the_form() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("agent.toml");
        std::fs::write(
            &path,
            "[models]\nfallback = [\"chain:paid\"]\n[models.chains]\npaid = [\"gpt-6-sol\"]\n",
        )
        .unwrap();
        let error = save_model_fallback(
            &path,
            &["chain:paid".to_string()],
            &["gpt-6-sol".to_string()],
        )
        .unwrap_err();
        assert!(error.to_string().contains("chain:"), "{error}");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("chain:paid")
        );
    }
}
