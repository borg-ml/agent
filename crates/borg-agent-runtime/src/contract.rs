use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;
use uuid::Uuid;

pub const REMOTE_PROTOCOL_VERSION: u16 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum CodingProvider {
    Codex,
    Claude,
    /// Official Google Antigravity agent over ACP; Google owns sign-in.
    Gemini,
    /// Anthropic API, driven by Borg with a user-supplied API key on a
    /// pay-as-you-go lane.
    ///
    /// Deliberately separate from `Claude`, which is the subscription lane that
    /// runs the unmodified Claude Code binary. They use different credentials
    /// and bill differently, so they are different providers rather than one
    /// provider with two routes, and a session can never drift from one lane
    /// into the other by changing a model.
    Anthropic,
    OpenCode,
    /// xAI Grok Build. The SuperGrok/X Premium subscription is reachable only
    /// through xAI's own CLI, so Borg drives it as a compatibility route.
    Grok,
    /// Meta Muse Code. The subscription only works through Meta's own CLI,
    /// signed in with a Meta Model API account, so Borg drives it as a
    /// compatibility route.
    Muse,
    Kimi,
    /// Z.ai GLM. Like Kimi, driven by Borg's native model client over the
    /// OpenAI-compatible wire format — no vendor CLI is involved.
    Glm,
    /// Alibaba Cloud Model Studio (Qwen), including its Coding Plan. Like GLM,
    /// driven by Borg's native model client over the OpenAI-compatible wire
    /// format — no vendor CLI is involved.
    Qwen,
    OpenRouter,
    /// Vercel AI Gateway, reached over its OpenAI-compatible
    /// endpoint at one base URL.
    Vercel,
    OpenAiCompatible,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[ts(export)]
pub enum ResponseLanguage {
    #[default]
    #[serde(rename = "auto")]
    #[ts(rename = "auto")]
    Auto,
    #[serde(rename = "en")]
    #[ts(rename = "en")]
    English,
    #[serde(rename = "zh-Hans")]
    #[ts(rename = "zh-Hans")]
    SimplifiedChinese,
    #[serde(rename = "zh-Hant")]
    #[ts(rename = "zh-Hant")]
    TraditionalChinese,
    #[serde(rename = "es")]
    #[ts(rename = "es")]
    Spanish,
    #[serde(rename = "pt-BR")]
    #[ts(rename = "pt-BR")]
    PortugueseBrazil,
    #[serde(rename = "fr")]
    #[ts(rename = "fr")]
    French,
    #[serde(rename = "de")]
    #[ts(rename = "de")]
    German,
    #[serde(rename = "ja")]
    #[ts(rename = "ja")]
    Japanese,
    #[serde(rename = "ko")]
    #[ts(rename = "ko")]
    Korean,
    #[serde(rename = "ru")]
    #[ts(rename = "ru")]
    Russian,
    #[serde(rename = "ar")]
    #[ts(rename = "ar")]
    Arabic,
}

impl ResponseLanguage {
    pub const ALL: [Self; 12] = [
        Self::Auto,
        Self::English,
        Self::SimplifiedChinese,
        Self::TraditionalChinese,
        Self::Spanish,
        Self::PortugueseBrazil,
        Self::French,
        Self::German,
        Self::Japanese,
        Self::Korean,
        Self::Russian,
        Self::Arabic,
    ];

    pub const fn code(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::English => "en",
            Self::SimplifiedChinese => "zh-Hans",
            Self::TraditionalChinese => "zh-Hant",
            Self::Spanish => "es",
            Self::PortugueseBrazil => "pt-BR",
            Self::French => "fr",
            Self::German => "de",
            Self::Japanese => "ja",
            Self::Korean => "ko",
            Self::Russian => "ru",
            Self::Arabic => "ar",
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::English => "English",
            Self::SimplifiedChinese => "Simplified Chinese",
            Self::TraditionalChinese => "Traditional Chinese",
            Self::Spanish => "Spanish",
            Self::PortugueseBrazil => "Portuguese (Brazil)",
            Self::French => "French",
            Self::German => "German",
            Self::Japanese => "Japanese",
            Self::Korean => "Korean",
            Self::Russian => "Russian",
            Self::Arabic => "Arabic",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        let normalized = value
            .trim()
            .to_lowercase()
            .replace(['_', '-', '(', ')'], " ");
        match normalized
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .as_str()
        {
            "auto" => Some(Self::Auto),
            "en" | "english" => Some(Self::English),
            "zh hans" | "simplified chinese" | "chinese simplified" => {
                Some(Self::SimplifiedChinese)
            }
            "zh hant" | "traditional chinese" | "chinese traditional" => {
                Some(Self::TraditionalChinese)
            }
            "es" | "spanish" | "español" => Some(Self::Spanish),
            "pt br" | "portuguese" | "portuguese brazil" | "brazilian portuguese" => {
                Some(Self::PortugueseBrazil)
            }
            "fr" | "french" | "français" => Some(Self::French),
            "de" | "german" | "deutsch" => Some(Self::German),
            "ja" | "japanese" | "日本語" => Some(Self::Japanese),
            "ko" | "korean" | "한국어" => Some(Self::Korean),
            "ru" | "russian" | "русский" => Some(Self::Russian),
            "ar" | "arabic" | "العربية" => Some(Self::Arabic),
            _ => None,
        }
    }

    pub const fn instruction(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::English => Some("Write assistant responses and drafted content in English."),
            Self::SimplifiedChinese => {
                Some("Write assistant responses and drafted content in Simplified Chinese.")
            }
            Self::TraditionalChinese => {
                Some("Write assistant responses and drafted content in Traditional Chinese.")
            }
            Self::Spanish => Some("Write assistant responses and drafted content in Spanish."),
            Self::PortugueseBrazil => {
                Some("Write assistant responses and drafted content in Brazilian Portuguese.")
            }
            Self::French => Some("Write assistant responses and drafted content in French."),
            Self::German => Some("Write assistant responses and drafted content in German."),
            Self::Japanese => Some("Write assistant responses and drafted content in Japanese."),
            Self::Korean => Some("Write assistant responses and drafted content in Korean."),
            Self::Russian => Some("Write assistant responses and drafted content in Russian."),
            Self::Arabic => Some("Write assistant responses and drafted content in Arabic."),
        }
    }
}

impl CodingProvider {
    pub const fn catalog_backend(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::Anthropic => "anthropic",
            Self::OpenCode => "open-code",
            Self::Grok => "grok",
            Self::Muse => "muse",
            Self::Kimi => "kimi",
            Self::Glm => "glm",
            Self::Qwen => "qwen",
            Self::OpenRouter => "openrouter",
            Self::Vercel => "vercel",
            Self::OpenAiCompatible => "openai-compatible",
        }
    }

    pub fn model_catalog(self) -> Option<borg_provider::ProviderModelCatalog> {
        borg_provider::model_catalog_for_backend(self.catalog_backend())
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
            Self::Gemini => "Antigravity",
            Self::Anthropic => "Anthropic API",
            Self::OpenCode => "OpenCode",
            Self::Grok => "Grok",
            Self::Muse => "Muse",
            Self::Kimi => "Kimi",
            Self::Glm => "GLM",
            Self::Qwen => "Qwen",
            Self::OpenRouter => "OpenRouter",
            Self::Vercel => "Vercel AI Gateway",
            Self::OpenAiCompatible => "OpenAI-compatible",
        }
    }

    /// Every provider, in the order an admission list or picker should show
    /// them.
    ///
    /// One place, so a tool schema or an admission list cannot quietly disagree
    /// with the enum by listing fewer routes than exist. `config_alias` is the
    /// serialized spelling, which is what those surfaces take.
    pub const ALL: [Self; 13] = [
        Self::Codex,
        Self::Claude,
        Self::Gemini,
        Self::Anthropic,
        Self::OpenCode,
        Self::Grok,
        Self::Muse,
        Self::Kimi,
        Self::Glm,
        Self::Qwen,
        Self::OpenRouter,
        Self::Vercel,
        Self::OpenAiCompatible,
    ];

    /// Every provider that publishes a fixed model catalog, in picker order.
    pub const CATALOG_PROVIDERS: [Self; 4] = [Self::Codex, Self::Claude, Self::Gemini, Self::Muse];

    /// The provider whose catalog lists `model`, if any. Model ids are unique
    /// across catalogs, so this is what lets the model picker offer models
    /// from providers other than the session's current one.
    pub fn for_model(model: &str) -> Option<Self> {
        let model = model.trim();
        Self::CATALOG_PROVIDERS
            .into_iter()
            .find(|provider| {
                provider.model_catalog().is_some_and(|catalog| {
                    catalog.selectable_models.iter().any(|(id, _)| *id == model)
                })
            })
            .or_else(|| (model == borg_provider::kimi_product_model()).then_some(Self::Kimi))
            .or_else(|| model.starts_with("gpt-").then_some(Self::Codex))
            .or_else(|| (model == borg_provider::glm_product_model()).then_some(Self::Glm))
            .or_else(|| (model == borg_provider::qwen_product_model()).then_some(Self::Qwen))
            .or_else(|| (model == borg_provider::grok_product_model()).then_some(Self::Grok))
            .or_else(|| {
                model
                    .strip_prefix("opencode/")
                    .or_else(|| model.strip_prefix("opencode-go/"))
                    .filter(|suffix| !suffix.is_empty())
                    .map(|_| Self::OpenCode)
            })
            .or_else(|| {
                (model == borg_provider::openrouter_product_model()
                    || borg_provider::openrouter_model_entries()
                        .iter()
                        .any(|entry| entry.id == model))
                .then_some(Self::OpenRouter)
            })
            .or_else(|| {
                borg_provider::vercel_model_entries()
                    .iter()
                    .any(|entry| entry.id == model)
                    .then_some(Self::Vercel)
            })
    }

    /// The provider half of the `provider/model` alias an operator writes in
    /// configuration, for example a `[compaction.budgets]` key. This is the
    /// enum's own serialized spelling, so a provider is named the same way in
    /// the config file and in the durable record of the session it configured.
    pub const fn config_alias(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::Anthropic => "anthropic",
            Self::OpenCode => "open_code",
            Self::Grok => "grok",
            Self::Muse => "muse",
            Self::Kimi => "kimi",
            Self::Glm => "glm",
            Self::Qwen => "qwen",
            Self::OpenRouter => "open_router",
            Self::Vercel => "vercel",
            Self::OpenAiCompatible => "open_ai_compatible",
        }
    }

    pub fn executable(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::OpenCode => "opencode",
            Self::Grok => "grok",
            Self::Muse => "muse",
            Self::Gemini => "agy",
            Self::Anthropic
            | Self::Kimi
            | Self::Glm
            | Self::Qwen
            | Self::OpenRouter
            | Self::Vercel
            | Self::OpenAiCompatible => "borg",
        }
    }

    pub fn supports_fast(self) -> bool {
        matches!(self, Self::Codex | Self::Claude)
    }

    pub fn uses_native_harness(self) -> bool {
        matches!(
            self,
            Self::Anthropic
                | Self::Kimi
                | Self::Glm
                | Self::Qwen
                | Self::OpenRouter
                | Self::Vercel
                | Self::OpenAiCompatible
        )
    }

    /// Whether a turn already running on this route can take a mid-turn steer.
    ///
    /// The route decides, not the provider name: an `opencode-go` model runs on
    /// Borg own harness, so it steers, while every other OpenCode model stays on
    /// the CLI compatibility route and cannot. The runtime still owns the final
    /// answer -- it resolves the durable route for the session -- so this is the
    /// caller-side reading of the same rule, used before the session is asked.
    pub fn supports_active_turn_steer(self, model: Option<&str>) -> bool {
        matches!(self, Self::Codex | Self::Claude | Self::Gemini)
            || self.uses_native_harness()
            || (self == Self::OpenCode
                && model.is_some_and(borg_provider::provider::opencode_model::is_go_model))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum PermissionMode {
    FullAccess,
    Auto,
    Manual,
}

impl<'de> Deserialize<'de> for PermissionMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum StoredPermissionMode {
            FullAccess,
            Auto,
            Manual,
            ReadOnly,
            WorkspaceWrite,
        }

        Ok(match StoredPermissionMode::deserialize(deserializer)? {
            StoredPermissionMode::FullAccess => Self::FullAccess,
            StoredPermissionMode::Auto => Self::Auto,
            StoredPermissionMode::Manual
            | StoredPermissionMode::ReadOnly
            | StoredPermissionMode::WorkspaceWrite => Self::Manual,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum SessionStatus {
    Starting,
    Ready,
    Running,
    WaitingForApproval,
    Completed,
    Failed,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum HostStatus {
    Online,
    Offline,
}

/// Security boundary provided by an enrolled host.
///
/// `TrustedUser` is the current local/remote-user mode: Borg bounds requests
/// and enforces permissions, but the worker still runs ordinary host
/// processes. `IsolatedHosted` is reserved for a worker that has an
/// independently enforced container/microVM (or equivalent) boundary. It is
/// deliberately not inferred from permission mode or from the presence of a
/// Python/Bun runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum HostExecutionProfile {
    #[default]
    TrustedUser,
    IsolatedHosted,
}

/// Host-local resource ceilings applied to model-authored runtime calls and
/// workspace operations. These are limits, not an isolation boundary: a
/// hosted worker still needs an independently enforced container/microVM and
/// a server-side admission decision before it may handle untrusted tenants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct HostResourceLimits {
    #[serde(default = "default_max_session_seconds")]
    pub max_session_seconds: u64,
    #[serde(default = "default_max_runtime_execution_ms")]
    pub max_runtime_execution_ms: u64,
    #[serde(default = "default_max_workspace_command_timeout_ms")]
    pub max_workspace_command_timeout_ms: u64,
    #[serde(default = "default_max_workspace_command_output_bytes")]
    pub max_workspace_command_output_bytes: u64,
    #[serde(default = "default_max_file_transfer_bytes")]
    pub max_file_transfer_bytes: u64,
    #[serde(default = "default_max_concurrent_sessions")]
    pub max_concurrent_sessions: u32,
    /// OS-level memory ceiling for an isolated hosted worker, in bytes.
    #[serde(default = "default_max_memory_bytes")]
    pub max_memory_bytes: u64,
    /// CPU quota for an isolated hosted worker, expressed as a percentage of
    /// one CPU (400 means four CPUs).
    #[serde(default = "default_max_cpu_percent")]
    pub max_cpu_percent: u32,
    /// Maximum process/thread count for an isolated hosted worker.
    #[serde(default = "default_max_processes")]
    pub max_processes: u32,
}

impl Default for HostResourceLimits {
    fn default() -> Self {
        Self {
            max_session_seconds: default_max_session_seconds(),
            max_runtime_execution_ms: default_max_runtime_execution_ms(),
            max_workspace_command_timeout_ms: default_max_workspace_command_timeout_ms(),
            max_workspace_command_output_bytes: default_max_workspace_command_output_bytes(),
            max_file_transfer_bytes: default_max_file_transfer_bytes(),
            max_concurrent_sessions: default_max_concurrent_sessions(),
            max_memory_bytes: default_max_memory_bytes(),
            max_cpu_percent: default_max_cpu_percent(),
            max_processes: default_max_processes(),
        }
    }
}

impl HostResourceLimits {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.max_session_seconds > 0,
            "max session duration must be positive"
        );
        anyhow::ensure!(
            self.max_runtime_execution_ms > 0,
            "max runtime execution timeout must be positive"
        );
        anyhow::ensure!(
            self.max_workspace_command_timeout_ms > 0,
            "max workspace command timeout must be positive"
        );
        anyhow::ensure!(
            self.max_workspace_command_output_bytes > 0,
            "max workspace command output limit must be positive"
        );
        anyhow::ensure!(
            self.max_file_transfer_bytes > 0,
            "max file transfer limit must be positive"
        );
        anyhow::ensure!(
            self.max_concurrent_sessions > 0,
            "max concurrent session limit must be positive"
        );
        anyhow::ensure!(
            self.max_memory_bytes > 0,
            "max memory limit must be positive"
        );
        anyhow::ensure!(self.max_cpu_percent > 0, "max CPU limit must be positive");
        anyhow::ensure!(self.max_processes > 0, "max process limit must be positive");
        Ok(())
    }
}

const fn default_max_session_seconds() -> u64 {
    24 * 60 * 60
}

const fn default_max_runtime_execution_ms() -> u64 {
    30 * 60 * 1000
}

const fn default_max_workspace_command_timeout_ms() -> u64 {
    30 * 60 * 1000
}

const fn default_max_workspace_command_output_bytes() -> u64 {
    1024 * 1024
}

const fn default_max_file_transfer_bytes() -> u64 {
    8 * 1024 * 1024
}

const fn default_max_concurrent_sessions() -> u32 {
    16
}

const fn default_max_memory_bytes() -> u64 {
    8 * 1024 * 1024 * 1024
}

const fn default_max_cpu_percent() -> u32 {
    400
}

const fn default_max_processes() -> u32 {
    512
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ProviderUsageWindow {
    pub label: String,
    pub used_percent: u8,
    pub resets_at: Option<DateTime<Utc>>,
    /// Global windows block the whole provider when exhausted. Model-scoped
    /// windows remain advisory because another model may still have capacity.
    pub global: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ProviderUsageAvailability {
    Available,
    Exhausted,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ProviderBankedReset {
    pub id: String,
    pub label: String,
    pub resets_left: u32,
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub clears: Vec<String>,
    pub usable_now: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ProviderUsage {
    pub availability: ProviderUsageAvailability,
    #[serde(default)]
    pub windows: Vec<ProviderUsageWindow>,
    pub detail: Option<String>,
    /// Provider-reported plan tier for a subscription lane (for example
    /// `pro`, `max`, `plus`). Secret-free; `None` when the provider does not
    /// report one or the usage probe has not run yet.
    #[serde(default)]
    pub plan: Option<String>,
    /// Total banked resets available on this account (including grants that
    /// may only be usable once a limit is reached).
    #[serde(default)]
    pub banked_reset_count: u32,
    /// Per-credit / per-grant details when the provider exposes them.
    #[serde(default)]
    pub banked_resets: Vec<ProviderBankedReset>,
}

/// One connected subscription login for a provider. Several can be connected
/// side by side; exactly one is active and is what the next turn bills.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ProviderAccount {
    /// The name the account was connected under.
    pub name: String,
    /// Whether turns on this provider currently use this login.
    pub active: bool,
    /// Provider-reported plan tier for this login, when known.
    #[serde(default)]
    pub plan: Option<String>,
    /// This login's own quota windows, including when each one resets.
    #[serde(default)]
    pub usage: Option<ProviderUsage>,
    /// Why this login's usage is unavailable, when the probe failed.
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ProviderCapability {
    pub provider: CodingProvider,
    pub installed: bool,
    pub version: Option<String>,
    /// True when at least one credential or endpoint which can authorize this
    /// lane is present. This is deliberately a boolean: no secret or token is
    /// ever sent to a model or persisted in the session journal.
    pub authenticated: bool,
    pub auth_detail: Option<String>,
    /// The authenticated/configured mechanisms currently usable on the host.
    /// Older remote payloads omitted this field, so an empty list means that
    /// the mechanism was not classified by that older host.
    #[serde(default)]
    pub auth_methods: Vec<ProviderAuthMethod>,
    /// Whether the host can admit a child on at least one model on this
    /// provider right now. This is stronger than `authenticated`: a provider
    /// CLI or endpoint may still be missing even when credentials exist.
    /// Model-specific admission may be narrower while a subscription is
    /// exhausted, as with OpenCode Go's free models.
    #[serde(default)]
    pub can_spawn: bool,
    /// Secret-free account capacity metadata. `None` means the provider does
    /// not expose a quota view or the probe was unavailable.
    #[serde(default)]
    pub usage: Option<ProviderUsage>,
    /// The lane a turn on this provider is billed against right now, chosen
    /// with the same precedence the provider adapter uses at run time (an
    /// explicit API key wins over a subscription session). `None` when the
    /// provider has no usable credential or an older host did not classify it.
    #[serde(default)]
    pub billing: Option<BillingLane>,
    /// Connected subscription logins, each with its own usage and reset times.
    /// Empty on API-key lanes and on hosts that predate named accounts.
    #[serde(default)]
    pub accounts: Vec<ProviderAccount>,
    /// Whether turns may move to another login of this provider on their own.
    /// `None` on hosts that predate account strategies.
    #[serde(default)]
    pub account_strategy: Option<AccountStrategy>,
}

/// What happens when a provider has several connected subscriptions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum AccountStrategy {
    /// The selected login stays selected until the user changes it.
    Manual,
    /// A turn may move to the login of the same provider with the most quota
    /// left. It never moves to API-key billing or another provider.
    Headroom,
    /// A turn may move to the login whose remaining quota expires first, so an
    /// allowance that would be lost at its reset is spent before a later one.
    #[default]
    Drain,
}

impl From<borg_provider::subscriptions::Strategy> for AccountStrategy {
    fn from(strategy: borg_provider::subscriptions::Strategy) -> Self {
        match strategy {
            borg_provider::subscriptions::Strategy::Manual => AccountStrategy::Manual,
            borg_provider::subscriptions::Strategy::Headroom => AccountStrategy::Headroom,
            borg_provider::subscriptions::Strategy::Drain => AccountStrategy::Drain,
        }
    }
}

/// Which account a provider turn is charged to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum BillingLane {
    /// A vendor subscription (ChatGPT Plus/Pro, Claude Pro/Max, GLM Coding
    /// Plan, OpenCode provider login). Token counters are informational.
    Subscription,
    /// Pay-as-you-go API credentials billed per token.
    ApiKey,
    /// A configured endpoint (local server or gateway) with no vendor billing.
    Endpoint,
}

impl ProviderCapability {
    /// Short, always-visible billing label for the composer status row:
    /// `api`, `endpoint`, the reported subscription tier (`pro`, `max`, …),
    /// or `sub` for a subscription whose tier is not known yet.
    pub fn billing_label(&self) -> Option<String> {
        Some(match self.billing? {
            BillingLane::ApiKey => "api".to_string(),
            BillingLane::Endpoint => "endpoint".to_string(),
            BillingLane::Subscription => self
                .usage
                .as_ref()
                .and_then(|usage| usage.plan.as_deref())
                .map(|plan| plan.trim().to_ascii_lowercase())
                .filter(|plan| !plan.is_empty())
                // Suffix the tier so a "max" plan is never mistaken for the
                // "max" effort level rendered beside it.
                .map(|plan| match (self.provider, plan.as_str()) {
                    // Only explicitly reported OpenAI tiers get a number; do
                    // not infer a tier from quota size or a generic "pro".
                    (CodingProvider::Codex, "pro_100" | "pro-100" | "pro 100" | "pro100") => {
                        "pro 100".to_string()
                    }
                    (CodingProvider::Codex, "pro_200" | "pro-200" | "pro 200" | "pro200") => {
                        "pro 200".to_string()
                    }
                    (CodingProvider::Codex, "pro_500" | "pro-500" | "pro 500" | "pro500") => {
                        "pro 500".to_string()
                    }
                    // Google reports "Google AI Pro"; the tier is what matters.
                    (CodingProvider::Gemini, plan) if plan.starts_with("google ai ") => {
                        format!("{} sub", &plan["google ai ".len()..])
                    }
                    _ => format!("{plan} sub"),
                })
                .unwrap_or_else(|| "sub".to_string()),
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ProviderAuthMethod {
    Subscription,
    ApiKey,
    Endpoint,
}

impl ProviderAuthMethod {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Subscription => "subscription",
            Self::ApiKey => "api key",
            Self::Endpoint => "endpoint",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct HostCapabilities {
    pub protocol_version: u16,
    pub providers: Vec<ProviderCapability>,
    pub roots: Vec<PathBuf>,
    pub can_launch: bool,
    /// Whether this host accepts bounded arbitrary shell scripts from the
    /// remote control plane.
    #[serde(default)]
    pub can_run_shell_commands: bool,
    /// Whether this host can create a fresh local terminal window.
    #[serde(default)]
    pub can_open_terminal: bool,
    /// Legacy payloads default to trusted user execution rather than making a
    /// security claim they never declared.
    #[serde(default)]
    pub execution_profile: HostExecutionProfile,
    /// Host-local ceilings. The Web control plane may use these for admission
    /// diagnostics, but it must not treat them as proof of isolation.
    #[serde(default)]
    pub resource_limits: HostResourceLimits,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_attachment: Option<WorkspaceAttachmentCapabilities>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct WorkspaceAttachmentCapabilities {
    #[serde(default)]
    pub presence_leases: bool,
    #[serde(default)]
    pub approval_provenance: bool,
    #[serde(default)]
    pub reconnect_sync_cursors: bool,
    /// The host enforces the launch attachment's participant command grants.
    #[serde(default)]
    pub participant_scoped_command_authority: bool,
}

/// Commands a workspace participant may authorize for an attached session.
/// The relay remains the transport authority; this limits which session actions
/// the enrolled host will accept for the attached participant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ParticipantCommandKind {
    Prompt,
    RecallQueuedPrompt,
    Configure,
    Approve,
    RespondToProviderInteraction,
    Goal,
    Todo,
    ExtensionCommand,
    Subagent,
    Interrupt,
    Compact,
    ClearContext,
    Stop,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ParticipantCommandAuthority {
    pub participant_id: Uuid,
    #[serde(default)]
    pub allowed: Vec<ParticipantCommandKind>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RemoteHostIdentity {
    pub host_id: Uuid,
    pub hostname: String,
    pub platform: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RemotePresenceLease {
    pub lease_id: Uuid,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RemoteApprovalProvenance {
    pub approval_id: String,
    pub approved_by_participant_id: Uuid,
    pub approved_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RemoteReconnectSyncCursors {
    pub command_cursor: u64,
    pub event_cursor: u64,
    pub live_revision: u64,
}

/// Optional workspace attachment carried with a launch command. It is metadata
/// for the existing session journal, never a second message/event log.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct WorkspaceAttachment {
    pub workspace_id: Option<Uuid>,
    pub participant_id: Option<Uuid>,
    /// Optional restriction for commands sent after this launch. Missing
    /// preserves legacy host behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_authority: Option<ParticipantCommandAuthority>,
    pub host_identity: Option<RemoteHostIdentity>,
    pub host_capabilities: Option<WorkspaceAttachmentCapabilities>,
    pub presence_lease: Option<RemotePresenceLease>,
    pub approval_provenance: Option<RemoteApprovalProvenance>,
    pub reconnect_sync_cursors: Option<RemoteReconnectSyncCursors>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RemoteHost {
    pub id: Uuid,
    pub name: String,
    pub status: HostStatus,
    pub platform: String,
    pub hostname: String,
    pub capabilities: HostCapabilities,
    pub last_seen_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<RemoteHostIdentity>,
}

/// Ephemeral, Web-issued MCP capability material for a canonical host turn.
/// The host fetches this over the authenticated control channel after launch,
/// so the relay's durable launch command never contains the short-lived token.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RuntimeMcpServer {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Opaque Web-issued references for environment values that are resolved
    /// just before the provider process starts. References never contain the
    /// secret itself.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secret_refs: BTreeMap<String, String>,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RuntimeMcpContext {
    /// Web audience binding for this ephemeral grant. Older control planes
    /// omit it and remain compatible; enrolled hosts validate it whenever it
    /// is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<Uuid>,
    /// The grant lifetime is separate from the provider token itself so the
    /// host can reject stale or unexpectedly long-lived control-plane data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    pub owner_id: Option<String>,
    #[serde(default)]
    pub allowed_scopes: Vec<String>,
    pub user_id: Option<String>,
    #[serde(default)]
    pub external_servers: Vec<RuntimeMcpServer>,
    pub api_token: Option<String>,
    /// Backward-compatible alternative to `api_token`: the host resolves this
    /// through the authenticated control plane before launching Borg MCP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_token_ref: Option<String>,
}

/// Controller-supplied provider access for one session.
///
/// This mirrors [`RuntimeMcpContext`]: it is in-memory launch state that can
/// carry short-lived credentials, so it is never serialized into the relay
/// journal and enrolled hosts derive their own provider access. It lets a
/// product controller (for example Borg Web) hand a session its provider
/// authentication, git credentials, and an OpenAI-compatible model gateway
/// without turning provider secrets into durable session state.
#[derive(Debug, Clone, Default)]
pub struct RuntimeProviderContext {
    /// Provider authentication bundle (Claude/OpenAI subscription files or
    /// API-key homes) prepared for this session.
    pub provider_auth: Option<borg_provider::provider::ChatProviderAuth>,
    /// Host-scoped git credentials for provider shell commands.
    pub git_credentials: Vec<borg_provider::provider::ChatGitCredential>,
    /// Server-selected OpenAI-compatible gateway (for example an enterprise
    /// policy route). The bearer token must never reach prompts or traces.
    pub model_gateway: Option<borg_provider::provider::ModelGateway>,
    /// Provider channel (Vertex, Bedrock, Azure OpenAI) for cloud-routed
    /// providers. `None` keeps the direct route.
    pub provider_channel: Option<borg_provider::ProviderChannel>,
    /// Overrides whether provider-native session history is persisted.
    pub persist_session: Option<bool>,
}

impl RuntimeProviderContext {
    /// True when the context carries nothing that changes provider access.
    pub fn is_empty(&self) -> bool {
        self.provider_auth.is_none()
            && self.git_credentials.is_empty()
            && self.model_gateway.is_none()
            && self.provider_channel.is_none()
            && self.persist_session.is_none()
    }
}

/// Controller-supplied identity for a session's local multiplayer workspace.
///
/// A host derives these from its own environment (`USER`, the launch cwd). A
/// product controller that runs the runtime in-process knows the real
/// authenticated participant and workspace name, so it supplies them here
/// instead of having the runtime invent host-local identities the product
/// database cannot resolve. In-memory only, like [`RuntimeMcpContext`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeWorkspaceIdentity {
    /// The durable participant id for the human in this workspace. Must be the
    /// identity the controller stores, not a host-local derivation.
    pub human_participant_id: Uuid,
    pub human_display_name: String,
    /// Participant id recorded for the executing agent. Defaults to the
    /// session's bound participant when unset.
    pub agent_participant_id: Option<Uuid>,
    pub agent_display_name: Option<String>,
    /// Workspace display name. Defaults to the launch directory's basename.
    pub workspace_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct LaunchSession {
    pub request_id: Uuid,
    pub cwd: PathBuf,
    pub provider: CodingProvider,
    pub model: Option<String>,
    pub effort: Option<String>,
    #[serde(default)]
    pub fast: Option<bool>,
    #[serde(default)]
    pub ultrafast: Option<bool>,
    #[serde(default)]
    pub response_language: ResponseLanguage,
    pub permission_mode: PermissionMode,
    pub name: Option<String>,
    pub initial_prompt: Option<String>,
    /// Provider-neutral runtime feature gates. Missing fields preserve legacy behavior.
    #[serde(default)]
    pub capabilities: SessionCapabilities,
    /// Maximum concurrently live child agents for this team. Missing values
    /// use Borg's current default and keep older launch payloads compatible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_concurrency_limit: Option<u32>,
    /// Canonical paths from active, trusted extension manifests for local
    /// execution. Enrolled hosts discard this controller hint and derive their
    /// own active catalog, so a serialized path never grants host access.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extension_skill_roots: Vec<PathBuf>,
    /// Optional autonomous-team policy. Absent preserves ordinary manual
    /// subagent behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "unknown")]
    pub team_policy: Option<crate::TeamPolicy>,
}

impl RuntimeMcpContext {
    pub(crate) fn provider_external_servers(&self) -> Vec<borg_provider::mcp::ExternalMcpServer> {
        self.external_servers
            .iter()
            .map(|server| borg_provider::mcp::ExternalMcpServer {
                name: server.name.clone(),
                command: server.command.clone(),
                args: server.args.clone(),
                env: server.env.clone(),
                allowed_tools: server.allowed_tools.clone(),
            })
            .collect()
    }
}

/// One entry of an ordered model fallback chain: the provider lane, model and
/// effort a turn runs on while this route has quota.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ModelRoute {
    pub provider: CodingProvider,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// A route never spends pay-as-you-go API credit unless this is set.
    #[serde(default)]
    pub allow_api_billing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SessionCapabilities {
    /// Explicit director grant for a child to use the user desktop. Not inherited.
    #[serde(default)]
    pub desktop: bool,
    /// Restricted roles (for example scouts) cannot acquire team authority.
    #[serde(default = "default_true")]
    pub director_eligible: bool,
    pub multiplayer: bool,
    pub subagents: bool,
    pub autonomous_team: bool,
    pub shared_work: bool,
    pub presence: bool,
    pub cloud_sync: bool,
    pub web_relay: bool,
    /// Keep interrupted subscription work queued and retry it after provider
    /// usage limits have had time to clear.
    #[serde(default = "default_true")]
    pub auto_resume_usage_limits: bool,
    /// Permit a goal to yield until a running watcher reports progress.
    #[serde(default = "default_true")]
    pub watcher_yield: bool,
    /// Let a human message resume a goal that a stop or a block left parked.
    /// Off by default: a message answers the human without silently putting
    /// the goal back to work, so resuming stays an explicit `/goal resume`.
    #[serde(default)]
    pub resume_paused_goal_on_message: bool,
    /// Ordered model routes. When the active route reaches a usage limit the
    /// session continues the same turn on the next route with quota, and
    /// returns to an earlier route once its limit resets. Empty keeps the
    /// single-route behaviour: wait for the limit to reset.
    #[serde(default)]
    pub model_fallback: Vec<ModelRoute>,
    /// Providers or model ids whose mid-turn human messages are framed with an
    /// instruction to address them in the next visible response. Those models
    /// otherwise fold the bare text silently into the running task; Codex
    /// answers such messages promptly on its own. Accepts `true` (the default
    /// set), `false` (nobody), or a list of provider names and model ids.
    #[serde(default)]
    #[ts(type = "Array<string>")]
    pub steer_reply_prompt: SteerReplyPrompt,
    /// Host-local provider authentication and admission state. This is safe
    /// model metadata, never a credential, and is refreshed at session launch
    /// by local and enrolled hosts.
    #[serde(default)]
    pub provider_capabilities: Vec<ProviderCapability>,
    /// Which new threads get a model-written title.
    #[serde(default)]
    pub thread_titles: crate::ThreadTitleScope,
    /// Title route as `MODEL[@EFFORT]` or `PROVIDER::MODEL[@EFFORT]`; unset
    /// uses the default helper model.
    #[serde(default)]
    pub title_model: Option<String>,
    /// Configured endpoint for a custom-provider title model. Holds a
    /// credential, so it is never serialized.
    #[serde(skip)]
    #[ts(skip)]
    pub title_gateway: Option<borg_provider::provider::ModelGateway>,
    /// Populated by an enrolled host after fetching the authenticated Web
    /// context grant. It is intentionally omitted from serialized launch
    /// state so short-lived credentials never enter the relay journal.
    #[serde(default, skip_serializing)]
    pub runtime_mcp_context: Option<RuntimeMcpContext>,
    /// Controller-supplied provider access for this session. Like
    /// `runtime_mcp_context`, it is omitted from serialized launch state so
    /// short-lived provider credentials never enter the relay journal. It is
    /// skipped rather than merely defaulted because it holds provider types
    /// that are intentionally not serializable.
    #[serde(skip)]
    #[ts(skip)]
    pub runtime_provider_context: Option<RuntimeProviderContext>,
    /// Trusted controller-supplied text appended to the provider system
    /// prompt for every turn of this session. A product controller uses it to
    /// layer its own operating instructions on top of the runtime's coding
    /// prompt. It is skipped from serialization because it can be large and is
    /// re-supplied by the controller at launch.
    #[serde(skip)]
    #[ts(skip)]
    pub system_prompt_appendix: Option<String>,
    /// Controller-supplied identity for this session's local multiplayer
    /// workspace. Unset keeps the host-local derivation. Never serialized.
    #[serde(skip)]
    #[ts(skip)]
    pub runtime_workspace_identity: Option<RuntimeWorkspaceIdentity>,
    /// Effective host limits for this session. This is populated by the
    /// canonical host and is never accepted as authority when supplied by a
    /// remote controller.
    #[serde(default, skip_serializing)]
    pub resource_limits: Option<HostResourceLimits>,
}

impl Default for SessionCapabilities {
    fn default() -> Self {
        Self {
            desktop: false,
            director_eligible: true,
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
            model_fallback: Vec::new(),
            steer_reply_prompt: SteerReplyPrompt::default(),
            provider_capabilities: Vec::new(),
            thread_titles: crate::ThreadTitleScope::default(),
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

const fn default_true() -> bool {
    true
}
/// Providers or model ids whose mid-turn human messages are framed with the
/// reply instruction. Serializes as the list; deserializes from `true` (the
/// default set), `false` (nobody), or an explicit list of provider names
/// (`"claude"`) and model ids (`"claude-fable-5-1"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct SteerReplyPrompt(pub Vec<String>);
impl Default for SteerReplyPrompt {
    /// Measured on real sessions: claude-fable-5-1 answers a mid-turn message
    /// after a median of nine tool calls; Codex answers at once. Fable 5.2
    /// replaces 5.1 in the picker and keeps its framing until measured apart.
    fn default() -> Self {
        Self(vec![
            "claude-fable-5-1".to_string(),
            "claude-fable-5-2".to_string(),
        ])
    }
}
impl SteerReplyPrompt {
    pub fn frames(&self, provider: CodingProvider, model: Option<&str>) -> bool {
        let provider_key = serde_json::to_value(provider)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_default();
        self.0
            .iter()
            .any(|entry| entry == &provider_key || model.is_some_and(|model| entry == model))
    }
}
impl<'de> Deserialize<'de> for SteerReplyPrompt {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Setting {
            Enabled(bool),
            Entries(Vec<String>),
        }
        Ok(match Setting::deserialize(deserializer)? {
            Setting::Enabled(true) => Self::default(),
            Setting::Enabled(false) => Self(Vec::new()),
            Setting::Entries(entries) => {
                if let Some(bad) = entries
                    .iter()
                    .find(|entry| entry.trim().is_empty() || entry.chars().any(char::is_whitespace))
                {
                    return Err(serde::de::Error::custom(format!(
                        "steer_reply_prompt entry {bad:?} is not a provider name or model id"
                    )));
                }
                Self(entries)
            }
        })
    }
}
impl SessionCapabilities {
    /// Whether a human steer sent to `provider` is framed with the reply
    /// instruction.
    pub fn frames_steers_for(&self, provider: CodingProvider, model: Option<&str>) -> bool {
        self.steer_reply_prompt.frames(provider, model)
    }
}

/// Render the secret-free provider admission snapshot that is appended to a
/// model's system instructions. Keep the order stable so a status refresh does
/// not perturb unrelated prompt bytes and provider caches.
pub fn provider_capabilities_prompt(capabilities: &[ProviderCapability]) -> String {
    if capabilities.is_empty() {
        return "Provider/subagent admission status is unavailable in this session. Do not assume a provider is usable; call `get_provider_capabilities` before spawning a child.".to_string();
    }

    let mut prompt = String::from(
        "Host-local provider/subagent admission status (safe metadata; never request or expose credentials):\n",
    );
    for provider in [
        CodingProvider::Codex,
        CodingProvider::Claude,
        CodingProvider::OpenCode,
        CodingProvider::Kimi,
        CodingProvider::OpenRouter,
        CodingProvider::OpenAiCompatible,
        CodingProvider::Muse,
    ] {
        let Some(capability) = capabilities.iter().find(|item| item.provider == provider) else {
            prompt.push_str(&format!(
                "- {}: status unknown; do not spawn until checked\n",
                provider.label()
            ));
            continue;
        };
        let methods = capability
            .auth_methods
            .iter()
            .map(|method| method.label())
            .collect::<Vec<_>>();
        let mechanism = if methods.is_empty() {
            if capability.authenticated {
                "credentials available (mechanism not classified)".to_string()
            } else {
                "no authenticated mechanism detected".to_string()
            }
        } else {
            format!("authenticated via {}", methods.join(" + "))
        };
        let usage = capability.usage.as_ref().map(provider_usage_text);
        let status = if capability.can_spawn {
            if capability
                .usage
                .as_ref()
                .is_some_and(|usage| usage.availability == ProviderUsageAvailability::Exhausted)
            {
                "READY (subscription exhausted; another authenticated route is available)"
            } else {
                "READY"
            }
        } else if capability
            .usage
            .as_ref()
            .is_some_and(|usage| usage.availability == ProviderUsageAvailability::Exhausted)
        {
            "NOT READY (usage exhausted)"
        } else if capability.authenticated {
            "NOT READY (credential present, but the provider executable/endpoint is unavailable)"
        } else {
            "NOT READY (not authenticated/configured)"
        };
        prompt.push_str(&format!("- {}: {status}; {mechanism}", provider.label()));
        if let Some(usage) = usage {
            prompt.push_str(&format!("; {usage}"));
        }
        if !capability.accounts.is_empty() {
            let accounts = capability
                .accounts
                .iter()
                .map(|account| {
                    let state = if account.active { "active" } else { "idle" };
                    let capacity = account
                        .usage
                        .as_ref()
                        .map(provider_usage_text)
                        .or_else(|| account.detail.clone())
                        .unwrap_or_else(|| "usage unknown".to_string());
                    format!("{} [{state}] {capacity}", account.name)
                })
                .collect::<Vec<_>>();
            prompt.push_str(&format!("; accounts: {}", accounts.join(" | ")));
        }
        prompt.push_str(".\n");
    }
    prompt.push_str(
        "Before cross-provider collaboration or consultation, call `get_provider_capabilities` for a fresh structured usage snapshot. Only use `spawn_agent`, `consult_peer`, or `consult_model` with a provider marked READY. Several subscription accounts can be connected per provider; `select_provider_account` switches which login the next turn bills, and both tools report what each account has left and when it resets.",
    );
    prompt
}

/// Availability plus one `left% (resets at)` figure per quota window, shared by
/// the provider line and each connected account so both read alike.
pub fn provider_usage_text(usage: &ProviderUsage) -> String {
    let availability = match usage.availability {
        ProviderUsageAvailability::Available => "available",
        ProviderUsageAvailability::Exhausted => "EXHAUSTED",
        ProviderUsageAvailability::Unknown => "unknown",
    };
    let windows = usage
        .windows
        .iter()
        .map(|window| {
            let left = 100_u8.saturating_sub(window.used_percent.min(100));
            match window.resets_at {
                Some(reset) => format!(
                    "{} {left}% left (resets {})",
                    window.label,
                    reset.to_rfc3339()
                ),
                None => format!("{} {left}% left", window.label),
            }
        })
        .collect::<Vec<_>>();
    if windows.is_empty() {
        format!("usage {availability}")
    } else {
        format!("usage {availability}: {}", windows.join(", "))
    }
}

/// Provider-neutral runtime capability names exposed to hosts and clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum SessionCapability {
    Multiplayer,
    Subagents,
    AutonomousTeam,
    SharedWork,
    Presence,
    CloudSync,
    WebRelay,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct InactiveCapability {
    pub capability: SessionCapability,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[ts(export)]
pub struct EffectiveCapabilities {
    pub director_eligible: bool,
    pub active: Vec<SessionCapability>,
    pub inactive: Vec<InactiveCapability>,
}

/// Journals written before a capability was retired (e.g. `telemetry`) must
/// still replay, so unknown capability entries are dropped on read.
impl<'de> Deserialize<'de> for EffectiveCapabilities {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Entry<T> {
            Known(T),
            Retired(serde::de::IgnoredAny),
        }
        #[derive(Deserialize)]
        struct Wire {
            #[serde(default = "default_true")]
            director_eligible: bool,
            active: Vec<Entry<SessionCapability>>,
            inactive: Vec<Entry<InactiveCapability>>,
        }
        fn known<T>(entries: Vec<Entry<T>>) -> Vec<T> {
            entries
                .into_iter()
                .filter_map(|entry| match entry {
                    Entry::Known(value) => Some(value),
                    Entry::Retired(_) => None,
                })
                .collect()
        }
        let wire = Wire::deserialize(deserializer)?;
        Ok(Self {
            director_eligible: wire.director_eligible,
            active: known(wire.active),
            inactive: known(wire.inactive),
        })
    }
}

impl SessionCapabilities {
    /// Apply dependency intersection at the execution boundary. A controller
    /// may request a capability, but it cannot make a dependent feature
    /// effective when its prerequisite was denied.
    pub fn apply_dependency_intersection(&mut self) -> EffectiveCapabilities {
        if !self.subagents {
            self.autonomous_team = false;
        }
        if !self.multiplayer {
            self.shared_work = false;
            self.presence = false;
        }
        if !self.cloud_sync {
            self.web_relay = false;
        }
        self.effective()
    }

    pub fn effective(&self) -> EffectiveCapabilities {
        let states = [
            (SessionCapability::Multiplayer, self.multiplayer, None),
            (SessionCapability::Subagents, self.subagents, None),
            (
                SessionCapability::AutonomousTeam,
                self.autonomous_team,
                (!self.subagents).then_some("requires subagents"),
            ),
            (
                SessionCapability::SharedWork,
                self.shared_work,
                (!self.multiplayer).then_some("requires multiplayer"),
            ),
            (
                SessionCapability::Presence,
                self.presence,
                (!self.multiplayer).then_some("requires multiplayer"),
            ),
            (SessionCapability::CloudSync, self.cloud_sync, None),
            (
                SessionCapability::WebRelay,
                self.web_relay,
                (!self.cloud_sync).then_some("requires cloud_sync"),
            ),
        ];
        let mut active = Vec::new();
        let mut inactive = Vec::new();
        for (capability, configured, dependency) in states {
            if configured && dependency.is_none() {
                active.push(capability);
            } else {
                inactive.push(InactiveCapability {
                    capability,
                    reason: if configured {
                        dependency
                            .unwrap_or("disabled by configuration")
                            .to_string()
                    } else {
                        "disabled by configuration".to_string()
                    },
                });
            }
        }
        EffectiveCapabilities {
            director_eligible: self.director_eligible,
            active,
            inactive,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RemoteSession {
    pub id: Uuid,
    pub host_id: Uuid,
    pub workspace_id: Option<Uuid>,
    pub name: String,
    #[serde(default)]
    pub latest_response: Option<String>,
    pub cwd: PathBuf,
    pub provider: CodingProvider,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: bool,
    #[serde(default)]
    pub ultrafast: bool,
    pub permission_mode: PermissionMode,
    pub provider_session_id: Option<String>,
    pub status: SessionStatus,
    pub last_event_sequence: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RecoveredPendingPrompt {
    pub message_id: Uuid,
    pub text: String,
    pub attachments: Vec<PathBuf>,
    pub output_schema: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PromptRecallReplacement {
    pub originals: Vec<Uuid>,
    #[serde(default)]
    pub known_attachment_originals: Vec<Uuid>,
    pub message_id: Uuid,
    pub text: String,
    pub attachments: Vec<PathBuf>,
    pub delivery: PromptDelivery,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum HostCommand {
    Launch {
        session_id: Uuid,
        request: Box<LaunchSession>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachment: Option<WorkspaceAttachment>,
    },
    Prompt {
        session_id: Uuid,
        message_id: Uuid,
        text: String,
        attachments: Vec<PathBuf>,
        output_schema: Option<Value>,
        delivery: PromptDelivery,
    },
    /// Provider input originating inside the agent team. This variant is
    /// host-local and must never be accepted from a remote participant.
    TeamPrompt {
        session_id: Uuid,
        message_id: Uuid,
        text: String,
        attachments: Vec<PathBuf>,
        output_schema: Option<Value>,
        delivery: PromptDelivery,
        /// The sender asked for a turn: like a person's message, it moves a
        /// blocking action to the background instead of waiting behind it.
        #[serde(default)]
        wake: bool,
    },
    ReplaceRecalledPrompt {
        session_id: Uuid,
        replacement: PromptRecallReplacement,
    },
    RecallQueuedPrompt {
        session_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<Uuid>,
    },
    /// A human `/team` broadcast: steer every active child. Host-local like `TeamPrompt`; never accepted from a
    /// remote participant.
    Broadcast {
        session_id: Uuid,
        text: String,
    },
    /// A human `/broadcast`: deliver one message to every Borg instance
    /// running on this machine, not just this session's team. Host-local for
    /// the same reason as `Broadcast` - accepting it from a remote participant
    /// would turn one relayed command into machine-wide fan-out.
    BroadcastInstances {
        session_id: Uuid,
        text: String,
    },
    /// End the active turn at once and start the queued human prompts. Unlike
    /// `Interrupt`, this does not pause the goal.
    FlushPendingInput {
        session_id: Uuid,
    },
    /// Internal atomic handoff of already-admitted pending input. Never accept
    /// this command from a remote participant or a client control socket.
    RecoverPendingInput {
        session_id: Uuid,
        prompts: Vec<RecoveredPendingPrompt>,
    },
    Configure {
        session_id: Uuid,
        action: SessionConfigAction,
    },
    Approve {
        session_id: Uuid,
        approval_id: String,
        decision: ApprovalDecision,
        /// Request event UUID, checked by the actor before resolving remote input.
        expected_request: Option<Uuid>,
        #[serde(skip)]
        #[ts(skip)]
        acknowledgement: Option<ApprovalAcknowledgement>,
        edited_input: Option<String>,
    },
    RespondToProviderInteraction {
        session_id: Uuid,
        interaction_id: String,
        response: Value,
        expected_request: Option<Uuid>,
        #[serde(skip)]
        #[ts(skip)]
        acknowledgement: Option<ApprovalAcknowledgement>,
    },
    Goal {
        session_id: Uuid,
        action: GoalAction,
    },
    AgentGoal {
        session_id: Uuid,
        action: GoalAction,
    },
    Todo {
        session_id: Uuid,
        action: TodoAction,
    },
    AgentTodo {
        session_id: Uuid,
        target_session_id: Uuid,
        action: TodoAction,
    },
    /// Execute a validated workflow-backed extension command from the
    /// user-facing command path. Arguments stay structured and host-local;
    /// the session actor applies the active immutable extension snapshot.
    ExtensionCommand {
        session_id: Uuid,
        invocation_id: Uuid,
        command: String,
        arguments: Value,
    },
    Subagent {
        session_id: Uuid,
        action: SubagentAction,
    },
    Interrupt {
        session_id: Uuid,
    },
    BackgroundAction {
        session_id: Uuid,
        target: Option<Uuid>,
        tool_call_id: String,
    },
    /// Stop a watch the agent armed with the `watch` tool.
    StopWatch {
        session_id: Uuid,
        watch_id: Uuid,
    },
    Compact {
        session_id: Uuid,
    },
    ClearContext {
        session_id: Uuid,
    },
    /// Drop an idle actor's retained in-memory context while keeping the
    /// session live. The durable journal is untouched; the next turn reloads
    /// it from the store.
    ReleaseRetainedContext {
        session_id: Uuid,
    },
    Stop {
        session_id: Uuid,
    },
    WorkspaceFilesystem {
        request: WorkspaceFilesystemRequest,
    },
    CancelWorkspaceFilesystem {
        request_id: Uuid,
    },
    WorkspaceCommand {
        request: WorkspaceCommandRequest,
    },
    CancelWorkspaceCommand {
        request_id: Uuid,
    },
    ShellCommand {
        request: HostShellCommandRequest,
    },
    OpenTerminal {
        request: OpenTerminalRequest,
    },
}

impl HostCommand {
    pub fn session_id(&self) -> Option<Uuid> {
        match self {
            Self::Launch { session_id, .. }
            | Self::Prompt { session_id, .. }
            | Self::TeamPrompt { session_id, .. }
            | Self::Broadcast { session_id, .. }
            | Self::BroadcastInstances { session_id, .. }
            | Self::RecallQueuedPrompt { session_id, .. }
            | Self::ReplaceRecalledPrompt { session_id, .. }
            | Self::FlushPendingInput { session_id }
            | Self::RecoverPendingInput { session_id, .. }
            | Self::Configure { session_id, .. }
            | Self::Approve { session_id, .. }
            | Self::RespondToProviderInteraction { session_id, .. }
            | Self::Goal { session_id, .. }
            | Self::AgentGoal { session_id, .. }
            | Self::Todo { session_id, .. }
            | Self::AgentTodo { session_id, .. }
            | Self::ExtensionCommand { session_id, .. }
            | Self::Subagent { session_id, .. }
            | Self::Interrupt { session_id }
            | Self::BackgroundAction { session_id, .. }
            | Self::StopWatch { session_id, .. }
            | Self::Compact { session_id }
            | Self::ClearContext { session_id }
            | Self::ReleaseRetainedContext { session_id }
            | Self::Stop { session_id } => Some(*session_id),
            Self::WorkspaceFilesystem { .. }
            | Self::CancelWorkspaceFilesystem { .. }
            | Self::WorkspaceCommand { .. }
            | Self::CancelWorkspaceCommand { .. }
            | Self::ShellCommand { .. }
            | Self::OpenTerminal { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum SessionConfigAction {
    SetModel {
        model: String,
    },
    /// Repoints the live session at another provider without relaunching it.
    /// The turn loop reads `launch.provider` fresh each turn, so the switch
    /// takes effect on the next prompt; the caller-side handler drops the
    /// provider session id, which belongs to the provider being left.
    SetProvider {
        provider: CodingProvider,
        model: Option<String>,
    },
    /// Atomic child control; rejection leaves the prior configuration intact.
    SetAgent {
        request_id: Uuid,
        provider: Option<CodingProvider>,
        model: Option<String>,
        effort: Option<String>,
        fast: Option<bool>,
        ultrafast: Option<bool>,
    },
    SetEffort {
        effort: String,
    },
    SetPermissionMode {
        permission_mode: PermissionMode,
    },
    SetFast {
        enabled: bool,
    },
    SetUltrafast {
        enabled: bool,
    },
    SetResponseLanguage {
        language: ResponseLanguage,
    },
}

/// Typed control plane for child sessions owned by one parent session actor.
///
/// The parent coordinator remains the topology authority. Remote transports
/// only enqueue these actions and observe the resulting durable event.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum SubagentAction {
    /// Human-only logical handoff, serialized by the physical host journal.
    Promote {
        request_id: Uuid,
        target: String,
        expected_epoch: u64,
    },
    /// Ensure one deterministic, provider-pinned child exists. This is used
    /// by client-side persistent lanes such as `/claude` and `/gpt`; unlike
    /// `spawn_agent`, it creates an idle child without spending a turn on an
    /// initial task message.
    Ensure {
        request_id: Uuid,
        task_name: String,
        provider: CodingProvider,
        model: Option<String>,
        effort: Option<String>,
    },
    /// Archive the current deterministic sidecar lane and replace it with a
    /// fresh child using the requested provider model and reasoning effort.
    Rotate {
        request_id: Uuid,
        task_name: String,
        provider: CodingProvider,
        model: Option<String>,
        effort: Option<String>,
    },
    List {
        request_id: Uuid,
        path_prefix: Option<String>,
    },
    Message {
        request_id: Uuid,
        target: String,
        message: String,
        delivery: PromptDelivery,
    },
    /// Send human-authored input directly to a child session.
    ///
    /// Unlike `Message`, this is not wrapped as an agent-to-agent team
    /// message. It is the remote/TUI equivalent of typing into that child's
    /// own composer.
    Prompt {
        request_id: Uuid,
        target: String,
        message_id: Uuid,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<PathBuf>,
        delivery: PromptDelivery,
    },
    RecallPrompt {
        request_id: Uuid,
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<Uuid>,
    },
    FlushPendingInput {
        request_id: Uuid,
        target: String,
    },
    /// Clear a child session's provider context while preserving its durable
    /// identity, journal, and lane routing.
    ClearContext {
        request_id: Uuid,
        target: String,
    },
    /// Change a child's live lane without replacing its session or transcript.
    Configure {
        request_id: Uuid,
        target: String,
        provider: Option<CodingProvider>,
        model: Option<String>,
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fast: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ultrafast: Option<bool>,
    },
    Interrupt {
        request_id: Uuid,
        target: String,
    },
    Stop {
        request_id: Uuid,
        target: String,
    },
    Approve {
        request_id: Uuid,
        target: String,
        approval_id: String,
        decision: ApprovalDecision,
    },
}

impl SubagentAction {
    pub fn request_id(&self) -> Uuid {
        match self {
            Self::Promote { request_id, .. }
            | Self::Ensure { request_id, .. }
            | Self::Rotate { request_id, .. }
            | Self::List { request_id, .. }
            | Self::Message { request_id, .. }
            | Self::Prompt { request_id, .. }
            | Self::RecallPrompt { request_id, .. }
            | Self::FlushPendingInput { request_id, .. }
            | Self::ClearContext { request_id, .. }
            | Self::Configure { request_id, .. }
            | Self::Interrupt { request_id, .. }
            | Self::Stop { request_id, .. }
            | Self::Approve { request_id, .. } => *request_id,
        }
    }
}

/// Logical team authority. Session ownership and stable team paths do not move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct TeamDirector {
    pub session_id: Uuid,
    pub path: String,
    pub epoch: u64,
}

/// Sender's relationship to the receiving instance when a receipt was recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum AgentMessageSenderRole {
    Director,
    Agent,
    Peer,
}

/// A watch armed by the agent (`watch` tool): a long-running command whose
/// output lines are delivered to the session as events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct WatchSummary {
    pub watch_id: Uuid,
    pub label: String,
    pub command: String,
    pub running: bool,
    #[ts(type = "string")]
    pub started_at: chrono::DateTime<chrono::Utc>,
    #[ts(type = "string | null")]
    pub last_event_at: Option<chrono::DateTime<chrono::Utc>>,
    pub event_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum SubagentControlOutcome {
    Director {
        director: TeamDirector,
    },
    Listed {
        agents: Vec<crate::SubagentSnapshot>,
    },
    Accepted {
        agent: Box<crate::SubagentSnapshot>,
    },
    Failed {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct WorkspaceCommandRequest {
    pub request_id: Uuid,
    pub workspace_id: Uuid,
    pub root_path: PathBuf,
    pub cwd: PathBuf,
    pub command: Vec<String>,
    pub timeout_ms: u64,
    pub output_max_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct WorkspaceCommandOutput {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub workspace_root: PathBuf,
    pub cwd: PathBuf,
    pub command: Vec<String>,
    pub timeout_seconds: u64,
    pub timed_out: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub output_max_bytes: u64,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub manifest_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum WorkspaceCommandOutcome {
    Success {
        output: Box<WorkspaceCommandOutput>,
    },
    Failure {
        code: WorkspaceCommandErrorCode,
        message: String,
        retryable: bool,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum WorkspaceCommandErrorCode {
    InvalidRoot,
    InvalidCwd,
    InvalidCommand,
    PermissionDenied,
    TimedOut,
    Cancelled,
    Indeterminate,
    Io,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct WorkspaceCommandResponse {
    pub request_id: Uuid,
    pub workspace_id: Uuid,
    pub outcome: WorkspaceCommandOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct HostShellCommandRequest {
    pub request_id: Uuid,
    pub cwd: PathBuf,
    pub command: String,
    pub timeout_ms: u64,
    pub output_max_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct HostShellCommandOutput {
    pub id: Uuid,
    pub cwd: PathBuf,
    pub command: String,
    pub timeout_seconds: u64,
    pub timed_out: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub output_max_bytes: u64,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum HostShellCommandOutcome {
    Success {
        output: Box<HostShellCommandOutput>,
    },
    Failure {
        code: WorkspaceCommandErrorCode,
        message: String,
        retryable: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct HostShellCommandResponse {
    pub request_id: Uuid,
    pub outcome: HostShellCommandOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct OpenTerminalRequest {
    pub request_id: Uuid,
    pub cwd: PathBuf,
    pub provider: CodingProvider,
    pub model: Option<String>,
    pub effort: Option<String>,
    #[serde(default)]
    pub fast: bool,
    #[serde(default)]
    pub ultrafast: bool,
    #[serde(default)]
    pub response_language: ResponseLanguage,
    pub permission_mode: PermissionMode,
    pub initial_prompt: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct OpenTerminalOutput {
    pub id: Uuid,
    pub cwd: PathBuf,
    pub terminal: String,
    pub pid: Option<u32>,
    pub started_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum OpenTerminalOutcome {
    Success {
        output: Box<OpenTerminalOutput>,
    },
    Failure {
        code: WorkspaceCommandErrorCode,
        message: String,
        retryable: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct OpenTerminalResponse {
    pub request_id: Uuid,
    pub outcome: OpenTerminalOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct WorkspaceFilesystemRequest {
    pub request_id: Uuid,
    pub workspace_id: Uuid,
    pub root_path: PathBuf,
    pub timeout_ms: u64,
    pub operation: WorkspaceFilesystemOperation,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum WorkspaceFilesystemOperation {
    List {
        path: PathBuf,
        limit: usize,
    },
    Stat {
        path: PathBuf,
    },
    ReadText {
        path: PathBuf,
        max_bytes: u64,
    },
    ReadBytes {
        path: PathBuf,
        max_bytes: u64,
    },
    WriteText {
        path: PathBuf,
        text: String,
        overwrite: bool,
        create_parent_dirs: bool,
    },
    WriteBytes {
        path: PathBuf,
        content_base64: String,
        overwrite: bool,
        create_parent_dirs: bool,
    },
    Mkdir {
        path: PathBuf,
        recursive: bool,
    },
    Move {
        from_path: PathBuf,
        to_path: PathBuf,
        overwrite: bool,
        create_parent_dirs: bool,
    },
    Copy {
        from_path: PathBuf,
        to_path: PathBuf,
        overwrite: bool,
        create_parent_dirs: bool,
        recursive: bool,
        max_entries: usize,
    },
    Delete {
        path: PathBuf,
        archive: bool,
        recursive: bool,
    },
}

impl WorkspaceFilesystemOperation {
    pub fn is_mutating(&self) -> bool {
        !matches!(
            self,
            Self::List { .. } | Self::Stat { .. } | Self::ReadText { .. } | Self::ReadBytes { .. }
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct WorkspaceFileEntry {
    pub name: String,
    pub path: PathBuf,
    pub kind: WorkspaceFileKind,
    pub bytes: Option<u64>,
    pub modified_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum WorkspaceFileKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum WorkspaceFilesystemOutput {
    Listed {
        path: PathBuf,
        entries: Vec<WorkspaceFileEntry>,
        limit: usize,
        truncated: bool,
    },
    Stat {
        entry: WorkspaceFileEntry,
    },
    Text {
        path: PathBuf,
        text: String,
        bytes: u64,
        max_bytes: u64,
        modified_at: Option<DateTime<Utc>>,
    },
    Bytes {
        path: PathBuf,
        content_base64: String,
        bytes: u64,
        max_bytes: u64,
        modified_at: Option<DateTime<Utc>>,
    },
    Mutated {
        operation: String,
        path: Option<PathBuf>,
        from_path: Option<PathBuf>,
        to_path: Option<PathBuf>,
        archived_path: Option<PathBuf>,
        bytes: Option<u64>,
        created: Option<bool>,
        changed: bool,
        files: Option<u64>,
        directories: Option<u64>,
        entries: Option<u64>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum WorkspaceFilesystemOutcome {
    Success {
        output: WorkspaceFilesystemOutput,
    },
    Failure {
        code: WorkspaceFilesystemErrorCode,
        message: String,
        retryable: bool,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum WorkspaceFilesystemErrorCode {
    InvalidPath,
    NotFound,
    AlreadyExists,
    NotAFile,
    NotADirectory,
    PayloadTooLarge,
    InvalidEncoding,
    PermissionDenied,
    TimedOut,
    Cancelled,
    Indeterminate,
    Io,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct WorkspaceFilesystemResponse {
    pub request_id: Uuid,
    pub workspace_id: Uuid,
    pub outcome: WorkspaceFilesystemOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum GoalAction {
    Set {
        objective: String,
        token_budget: Option<u64>,
    },
    Pause,
    Resume,
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum GoalStatus {
    Active,
    Paused,
    Blocked,
    UsageLimited,
    BudgetLimited,
    Complete,
}

impl GoalStatus {
    pub fn is_active(self) -> bool {
        self == Self::Active
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SessionGoal {
    pub id: Uuid,
    pub objective: String,
    pub status: GoalStatus,
    pub token_budget: Option<u64>,
    pub tokens_used: u64,
    pub time_used_seconds: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl SessionGoal {
    pub fn new(objective: String, token_budget: Option<u64>) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            objective,
            status: GoalStatus::Active,
            token_budget,
            tokens_used: 0,
            time_used_seconds: 0,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn remaining_tokens(&self) -> Option<u64> {
        self.token_budget
            .map(|budget| budget.saturating_sub(self.tokens_used))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelGoalStatus {
    Active,
    Complete,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionGoalToolRequest {
    Get,
    Create {
        objective: String,
        token_budget: Option<u64>,
    },
    Update {
        status: ModelGoalStatus,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGoalToolResponse {
    pub goal: Option<SessionGoal>,
    pub remaining_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum TodoAction {
    Replace { items: Vec<TodoItemUpdate> },
    Add { content: String },
    SetStatus { id: Uuid, status: PlanItemStatus },
    Remove { id: Uuid },
    Clear,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionTodoToolRequest {
    Get,
    Update {
        items: Vec<TodoItemUpdate>,
        #[serde(default)]
        expected_revision: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTodoToolResponse {
    pub items: Vec<PlanItem>,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum PromptDelivery {
    /// Admit immediately and promote at the next safe provider-turn boundary.
    Steer,
    /// Keep pending until the session would otherwise become idle.
    Queue,
}

type ApprovalReceiptSender =
    std::sync::Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Result<(), String>>>>>;
/// In-process actor receipt. Clones share a single completion; never serialized.
#[derive(Debug, Clone)]
pub struct ApprovalAcknowledgement(ApprovalReceiptSender);

impl ApprovalAcknowledgement {
    pub fn channel() -> (Self, tokio::sync::oneshot::Receiver<Result<(), String>>) {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        (
            Self(std::sync::Arc::new(std::sync::Mutex::new(Some(sender)))),
            receiver,
        )
    }
    pub fn is_waiting(&self) -> bool {
        self.0
            .lock()
            .expect("approval receipt lock")
            .as_ref()
            .is_some_and(|sender| !sender.is_closed())
    }

    pub fn complete(&self, result: Result<(), String>) {
        if let Some(sender) = self.0.lock().expect("approval receipt lock").take() {
            let _ = sender.send(result);
        }
    }
}

/// Executor resolution: replacement input is consumed by the executor, never replayed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ApprovalResolution {
    pub decision: ApprovalDecision,
    pub edited_input: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ApprovalDecision {
    AllowOnce,
    AllowSession,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum EventActor {
    User,
    Assistant,
    Tool,
    System,
}

/// Most images one user message carries: Anthropic's per-request limit, the
/// strictest of the native providers. A send with more is split into
/// consecutive messages before admission, so no frontend ever refuses one.
pub const MAX_PROMPT_IMAGES: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum MessageStatus {
    Queued,
    InProgress,
    Complete,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum SessionPayloadKind {
    ToolInput,
    ToolOutput,
    ToolResultInput,
    /// The exact text handed to a subscription provider for one turn. It is
    /// journaled so a later reader can audit what the model actually received
    /// instead of re-deriving the framing and projection in code.
    ProviderPrompt,
    /// One native-harness provider model message, deferred out of the event
    /// body when it exceeds the inline limit. It is replayed verbatim, so the
    /// exact bytes must survive the move to the side table.
    ProviderModelMessage,
}

impl SessionPayloadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ToolInput => "tool_input",
            Self::ToolOutput => "tool_output",
            Self::ToolResultInput => "tool_result_input",
            Self::ProviderPrompt => "provider_prompt",
            Self::ProviderModelMessage => "provider_model_message",
        }
    }
}

/// Provider-event kind carrying the exact text one subscription turn received.
/// The `prompt` field is deferred to a [`SessionPayloadKind::ProviderPrompt`]
/// payload when it exceeds the inline limit.
pub const PROVIDER_PROMPT_EVENT_KIND: &str = "provider_prompt";
pub const PROVIDER_PROMPT_FIELD: &str = "prompt";
pub const PROVIDER_PROMPT_REF_FIELD: &str = "prompt_ref";

/// Provider-event kind carrying one native-harness model message. Its whole
/// `payload` is deferred to a [`SessionPayloadKind::ProviderModelMessage`]
/// payload when it exceeds the inline limit; the reference rides inside the
/// deferred marker so replay can resolve it.
pub const NATIVE_MODEL_MESSAGE_EVENT_KIND: &str = "native_model_message";
pub const PROVIDER_PAYLOAD_REF_FIELD: &str = "provider_ref";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SessionPayloadRef {
    pub id: Uuid,
    pub kind: SessionPayloadKind,
    pub byte_len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum RuntimeProcessStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum RuntimeProcessStatus {
    Exited,
    TimedOut,
    Terminated,
    Failed,
    Orphaned,
}

/// The execution engine selected for an extension workflow. `blu` remains the
/// compatibility default; the other variants are supervised user-provided
/// runtimes rather than engines linked into Borg.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum WorkflowRuntime {
    #[default]
    Blu,
    Python,
    Ipython,
    Javascript,
    Typescript,
}

impl WorkflowRuntime {
    pub fn label(self) -> &'static str {
        match self {
            Self::Blu => "blu",
            Self::Python => "python",
            Self::Ipython => "ipython",
            Self::Javascript => "javascript",
            Self::Typescript => "typescript",
        }
    }

    pub fn source_extension(self) -> &'static str {
        self.source_extensions()[0]
    }

    /// Source suffixes accepted by this runtime. Blu owns the Lua-family
    /// entrypoints; `.lua` and `.luau` are not separate external runtimes.
    pub fn source_extensions(self) -> &'static [&'static str] {
        match self {
            Self::Blu => &["blu", "lua", "luau"],
            Self::Python | Self::Ipython => &["py"],
            Self::Javascript => &["js"],
            Self::Typescript => &["ts"],
        }
    }

    pub fn accepts_source_extension(self, extension: &str) -> bool {
        self.source_extensions()
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(extension))
    }

    /// Best-effort executable defaults. A manifest may override the command;
    /// discovery deliberately does not fail just because an optional runtime
    /// is not installed on this host.
    pub fn default_command(self) -> &'static str {
        match self {
            Self::Blu => "",
            Self::Python => "python3",
            Self::Ipython => "ipython",
            Self::Javascript => "bun",
            Self::Typescript => "bun",
        }
    }

    pub fn is_embedded(self) -> bool {
        matches!(self, Self::Blu)
    }
}

/// Speed tiers a model offers beyond Standard, which is always available.
/// Anything the runtime could not confirm is unsupported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SpeedSupport {
    pub fast: bool,
    pub ultrafast: bool,
}

macro_rules! define_session_event_kind {
    (
        $(
            $(#[doc = $vdoc:expr])*
            $variant:ident $({
                $(
                    $(#[doc = $fdoc:expr])*
                    $(#[serde($($fserde:tt)*)])*
                    $(#[ts($($fts:tt)*)])*
                    $field:ident : $fty:ty
                ),* $(,)?
            })?
        ),* $(,)?
    ) => {
        #[derive(Debug, Clone, TS)]
        #[ts(export, tag = "type", rename_all = "snake_case")]
        pub enum SessionEventKind {
            $(
                $(#[doc = $vdoc])*
                $variant $({
                    $(
                        $(#[doc = $fdoc])*
                        $(#[ts($($fts)*)])*
                        $field: $fty,
                    )*
                })?,
            )*
            /// Event written by a newer or older Borg version whose `"type"`
            /// tag is not recognized by this binary. Preserved losslessly so
            /// journal replay and storage maintenance never fail or drop rows.
            #[ts(skip)]
            Unknown {
                event_type: String,
                payload: Value,
            },
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum KnownSessionEventType {
            $($variant,)*
        }

        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum KnownSessionEventKind {
            $(
                $variant $({
                    $(
                        $(#[serde($($fserde)*)])*
                        $field: $fty,
                    )*
                })?,
            )*
        }

        #[derive(Serialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum KnownSessionEventKindRef<'a> {
            $(
                $variant $({
                    $(
                        $(#[serde($($fserde)*)])*
                        $field: &'a $fty,
                    )*
                })?,
            )*
        }

        impl From<KnownSessionEventKind> for SessionEventKind {
            fn from(value: KnownSessionEventKind) -> Self {
                match value {
                    $(
                        KnownSessionEventKind::$variant $({ $($field),* })? => {
                            Self::$variant $({ $($field),* })?
                        }
                    ),*
                }
            }
        }

        impl Serialize for SessionEventKind {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                match self {
                    $(
                        Self::$variant $({ $($field),* })? => {
                            KnownSessionEventKindRef::$variant $({ $($field),* })?
                                .serialize(serializer)
                        }
                    ),*
                    Self::Unknown { event_type, payload } => {
                        if let Some(obj) = payload.as_object()
                            && obj.get("type").and_then(Value::as_str) == Some(event_type.as_str())
                        {
                            payload.serialize(serializer)
                        } else {
                            let mut obj = payload.as_object().cloned().unwrap_or_default();
                            obj.insert("type".to_string(), Value::String(event_type.clone()));
                            Value::Object(obj).serialize(serializer)
                        }
                    }
                }
            }
        }

        impl<'de> Deserialize<'de> for SessionEventKind {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = Value::deserialize(deserializer)?;
                let event_type = value
                    .as_object()
                    .and_then(|map| map.get("type"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        serde::de::Error::custom(
                            "session event kind must be an object with a string `type` field",
                        )
                    })?
                    .to_owned();
                if serde_json::from_value::<KnownSessionEventType>(Value::String(
                    event_type.clone(),
                ))
                .is_ok()
                {
                    serde_json::from_value::<KnownSessionEventKind>(value)
                        .map(Self::from)
                        .map_err(serde::de::Error::custom)
                } else {
                    Ok(Self::Unknown {
                        event_type,
                        payload: value,
                    })
                }
            }
        }
    };
}

define_session_event_kind! {
    SessionStarted,
    /// A durable name for this session, independent of its changing preview.
    SessionTitled {
        title: String,
        #[serde(default)]
        generated: bool,
        #[serde(default)]
        usage_tokens: Option<u64>,
        /// The helper route that wrote a generated title.
        #[serde(default)]
        model: Option<String>,
    },
    SessionConfigured {
        cwd: PathBuf,
        provider: CodingProvider,
        model: Option<String>,
        effort: Option<String>,
        #[serde(default)]
        fast: bool,
        #[serde(default)]
        ultrafast: bool,
        #[serde(default)]
        response_language: ResponseLanguage,
        permission_mode: PermissionMode,
        /// The speed tiers the selected model offers on this session's
        /// credentials, as the runtime host last confirmed them.
        #[serde(default)]
        speed_support: SpeedSupport,
    },
    /// Host-local, secret-free provider admission state captured when the
    /// session actor starts or resumes. It is durable metadata, not model
    /// context, so every provider lane can make the same spawn decision after
    /// a crash or reconnect.
    ProviderCapabilitiesUpdated {
        providers: Vec<ProviderCapability>,
    },
    /// The host-normalized capability intersection for this session. It is
    /// durable metadata so a reconnect does not reinterpret a controller's
    /// requested flags differently from the original actor.
    EffectiveCapabilitiesUpdated {
        capabilities: EffectiveCapabilities,
    },
    /// Effective provider configuration captured for one admitted turn.
    ///
    /// `SessionConfigured` may change while this turn is still running; this
    /// snapshot keeps provider telemetry and assistant attribution attached
    /// to the configuration that actually produced them.
    TurnStarted {
        message_id: Uuid,
        provider: CodingProvider,
        model: Option<String>,
        effort: Option<String>,
        #[serde(default)]
        fast: bool,
        #[serde(default)]
        ultrafast: bool,
    },
    StatusChanged {
        status: SessionStatus,
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lifecycle: Option<crate::SubagentLifecycle>,
    },
    Message {
        message_id: Uuid,
        actor: EventActor,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<PathBuf>,
        status: MessageStatus,
        delivery: Option<PromptDelivery>,
    },
    /// Append-only assistant text for the live observer. Cumulative Message
    /// snapshots remain authoritative for recovery and completion.
    MessageDelta {
        message_id: Uuid,
        delta: String,
    },
    /// A producer-minted identity for one reasoning execution block.
    ReasoningBlockStarted {
        reasoning_id: Uuid,
    },
    ReasoningBlockDelta {
        reasoning_id: Uuid,
        delta: String,
    },
    ReasoningBlockSnapshot {
        reasoning_id: Uuid,
        text: String,
    },
    ReasoningBlockCompleted {
        reasoning_id: Uuid,
    },
    /// Append-only reasoning text for the live observer.
    ReasoningTextDelta {
        delta: String,
    },
    ReasoningDelta {
        text: String,
    },
    /// The provider has ended its reasoning item. This freezes the displayed
    /// thinking duration independently from any later tool boundary.
    ReasoningCompleted,
    ToolStarted {
        tool_call_id: String,
        name: String,
        input: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_ref: Option<SessionPayloadRef>,
        /// Set when a running command called this capability through Borg's
        /// tool socket. The call is shown and journaled like any other, but it
        /// is the command's work, never a model tool call, so it stays out of
        /// replayed model context.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_call_id: Option<String>,
    },
    /// A provider supplied a newer snapshot of an in-progress tool call.
    /// Updates replace the pending presentation and never create another
    /// model-context tool call.
    ToolUpdated {
        tool_call_id: String,
        name: String,
        input: Value,
    },
    ToolCompleted {
        tool_call_id: String,
        output: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_ref: Option<SessionPayloadRef>,
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_ref: Option<SessionPayloadRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_call_id: Option<String>,
    },
    /// Code-mode output belongs to the invoking action, not the shared worker.
    /// Live deltas have no status; a detached completion replaces the preview.
    RuntimeToolOutput {
        tool_call_id: String,
        output: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
    },
    /// A native process has been admitted to the session runtime. Process
    /// handles are host-local, so these events are durable for recovery but
    /// deliberately never become model context or fork history.
    RuntimeProcessStarted {
        process_id: Uuid,
        pid: u32,
        command: String,
        cwd: PathBuf,
        /// The tool call that started the process, when it ran as an action.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
    },
    RuntimeProcessOutput {
        process_id: Uuid,
        stream: RuntimeProcessStream,
        chunk: String,
    },
    RuntimeProcessCompleted {
        process_id: Uuid,
        pid: u32,
        status: RuntimeProcessStatus,
        exit_code: Option<i32>,
        timed_out: bool,
        stdout: String,
        stderr: String,
        stdout_omitted_bytes: usize,
        stderr_omitted_bytes: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        changes: Vec<crate::CommandChange>,
    },
    /// Durable lifecycle for an embedded Blu workflow. These events are
    /// runtime journal entries rather than model transcript content.
    BluWorkflowStarted {
        workflow_id: Uuid,
        source_hash: String,
        name: String,
    },
    BluWorkflowCallRequested {
        workflow_id: Uuid,
        call_id: u64,
        operation: String,
        request: Value,
    },
    BluWorkflowCallCompleted {
        workflow_id: Uuid,
        call_id: u64,
        operation: String,
        response: Option<Value>,
        error: Option<String>,
    },
    BluWorkflowCompleted {
        workflow_id: Uuid,
        source_hash: String,
        success: bool,
        result: Option<Value>,
        error: Option<String>,
    },
    /// Durable lifecycle for a user-selected external workflow runtime.
    /// These events intentionally carry artifact identity so changing a
    /// script, interpreter selection, or entrypoint cannot silently replay a
    /// previous result under different semantics.
    RuntimeWorkflowStarted {
        workflow_id: Uuid,
        runtime: WorkflowRuntime,
        artifact_hash: String,
        name: String,
    },
    RuntimeWorkflowCallRequested {
        workflow_id: Uuid,
        call_id: u64,
        operation: String,
        request: Value,
    },
    RuntimeWorkflowCallCompleted {
        workflow_id: Uuid,
        call_id: u64,
        operation: String,
        response: Option<Value>,
        error: Option<String>,
    },
    RuntimeWorkflowCompleted {
        workflow_id: Uuid,
        runtime: WorkflowRuntime,
        artifact_hash: String,
        success: bool,
        result: Option<Value>,
        stdout: String,
        stderr: String,
        exit_code: Option<i32>,
        error: Option<String>,
    },
    ApprovalRequested {
        approval_id: String,
        title: String,
        detail: String,
        command: Option<String>,
    },
    ApprovalResolved {
        approval_id: String,
        decision: ApprovalDecision,
    },
    ProviderInteractionRequested {
        interaction_id: String,
        kind: String,
        title: String,
        detail: String,
        payload: Value,
    },
    ProviderInteractionResolved {
        interaction_id: String,
        response: Value,
    },
    PlanUpdated {
        items: Vec<PlanItem>,
    },
    /// Read-only projection of the workspace's assigned ordered todo list.
    PlanProjected {
        participant_id: Uuid,
        items: Vec<PlanItem>,
        workspace_revision: u64,
    },
    AgentPlanProjected {
        session_id: Uuid,
        participant_id: Uuid,
        items: Vec<PlanItem>,
        workspace_revision: u64,
    },
    UsageUpdated {
        #[serde(default)]
        provider_duration_ms: u64,
        /// The durable user-turn message this usage belongs to. Older events
        /// omit it; clients must treat those as legacy telemetry only.
        #[serde(default)]
        turn_id: Option<Uuid>,
        /// Whether the subscription adapter reused its native context for
        /// this turn. `None` means the route did not expose this distinction.
        #[serde(default)]
        provider_context_reused: Option<bool>,
        input_tokens: u64,
        output_tokens: u64,
        cached_input_tokens: u64,
        #[serde(default)]
        cache_creation_input_tokens: u64,
        #[serde(default)]
        total_tokens: u64,
        #[serde(default)]
        cost_microusd: Option<u64>,
        #[serde(default)]
        cost_basis: String,
        cost_usd: Option<f64>,
        #[serde(default)]
        context_tokens: Option<u64>,
        #[serde(default)]
        context_window_tokens: Option<u64>,
    },
    ContextWindowUpdated {
        context_tokens: u64,
        context_window_tokens: u64,
    },
    ContextCleared,
    /// The set of watches armed in this session changed (started, emitted,
    /// exited, or stopped). Carries the full current list.
    WatchesChanged {
        watches: Vec<WatchSummary>,
    },
    GoalUpdated {
        goal: SessionGoal,
    },
    GoalCleared {
        goal_id: Uuid,
    },
    /// `/team` send and subsequent durable recipient acknowledgements. Recipient IDs
    /// are the live team targets at send time, not all workspace members.
    TeamBroadcastUpdated {
        message_id: Uuid,
        text: String,
        recipient_ids: Vec<Uuid>,
        acknowledged: u32,
        #[serde(default)]
        steered: bool,
    },
    AgentMessageReceived {
        message_id: Uuid,
        sender_id: Uuid,
        sender_name: String,
        text: String,
        /// Whether the sender was this session's own descendant when the
        /// receipt was recorded. Recorded once so views never infer it from
        /// a bounded child cache; absent in journals from before this field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        from_child: Option<bool>,
        /// Durable instance membership and logical authority; absent in older journals.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        sender_role: Option<AgentMessageSenderRole>,
    },
    /// Legacy journal compatibility only; ignored during replay.
    UserStopChanged {
        engaged: bool,
    },
    /// Durable admission manifest in the child's journal, before its actor starts.
    SubagentRegistered {
        agent: crate::SubagentSnapshot,
    },
    SubagentActivity {
        activity: crate::SubagentActivityKind,
        agent: crate::SubagentSnapshot,
        event: Option<Box<SessionEvent>>,
    },
    TeamDirectorChanged {
        director: TeamDirector,
    },
    SubagentControl {
        request_id: Uuid,
        outcome: SubagentControlOutcome,
    },
    ProviderSessionLinked {
        provider_session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_contract_version: Option<u32>,
    },
    PromptRecallResolved {
        message_id: Uuid,
        recalled: bool,
    },
    PromptReplacementCommitted {
        message_id: Uuid,
        replacement_id: Uuid,
    },
    PromptReplacementResolved {
        message_id: Uuid,
        sent: bool,
        originals_consumed: bool,
    },
    PromptRecalled {
        message_id: Uuid,
        text: String,
        attachments: Vec<PathBuf>,
    },
    /// Terminal boundary for exactly one admitted prompt.
    ///
    /// Session readiness is lifecycle state and must not be used to infer
    /// that a particular turn completed: a session can emit `Ready` while
    /// another queued prompt is being admitted. Consumers correlate on the
    /// original prompt message id instead.
    TurnCompleted {
        message_id: Uuid,
        provider_session_id: Option<String>,
        final_text: String,
        error: Option<String>,
    },
    ProviderEvent {
        provider: CodingProvider,
        kind: String,
        payload: Value,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PlanItem {
    pub id: Uuid,
    pub content: String,
    pub status: PlanItemStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct AgentPlanProjection {
    pub participant_id: Uuid,
    pub items: Vec<PlanItem>,
    pub workspace_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[ts(export)]
pub struct TodoItemUpdate {
    pub id: Option<Uuid>,
    pub content: String,
    pub status: PlanItemStatus,
}

impl<'de> Deserialize<'de> for TodoItemUpdate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Wire {
            #[serde(default, alias = "item_id")]
            id: Option<String>,
            #[serde(
                default,
                alias = "step",
                alias = "description",
                alias = "title",
                alias = "text"
            )]
            content: Option<String>,
            #[serde(default)]
            status: Option<PlanItemStatus>,
        }

        let wire = Wire::deserialize(deserializer)?;
        Ok(Self {
            id: wire.id.and_then(|value| Uuid::parse_str(&value).ok()),
            content: wire.content.unwrap_or_default(),
            status: wire.status.unwrap_or(PlanItemStatus::Pending),
        })
    }
}

pub type PlanItemStatus = crate::WorkStatus;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SessionEvent {
    pub id: Uuid,
    pub session_id: Uuid,
    pub sequence: u64,
    pub created_at: DateTime<Utc>,
    pub kind: SessionEventKind,
}

impl SessionEvent {
    pub fn new(session_id: Uuid, sequence: u64, kind: SessionEventKind) -> Self {
        Self {
            id: Uuid::new_v4(),
            session_id,
            sequence,
            created_at: Utc::now(),
            kind,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn unknown_session_event_kinds_round_trip_losslessly_while_corrupt_rows_fail() {
        let session_id = Uuid::new_v4();
        let future_event_json = json!({
            "id": Uuid::new_v4(),
            "session_id": session_id,
            "sequence": 7,
            "created_at": Utc::now(),
            "kind": {
                "type": "future_runtime_metric",
                "tool_call_id": "call-1",
                "latency_ms": 42
            }
        });
        let decoded: SessionEvent = serde_json::from_value(future_event_json.clone()).unwrap();
        match &decoded.kind {
            SessionEventKind::Unknown {
                event_type,
                payload,
            } => {
                assert_eq!(event_type, "future_runtime_metric");
                assert_eq!(payload["latency_ms"], 42);
            }
            other => panic!("expected Unknown variant, got {other:?}"),
        }
        assert_eq!(serde_json::to_value(&decoded).unwrap(), future_event_json);

        // Nested child event inside SubagentActivity also decodes and round-trips losslessly.
        let child_id = Uuid::new_v4();
        let now = Utc::now();
        let nested_json = json!({
            "id": Uuid::new_v4(),
            "session_id": session_id,
            "sequence": 8,
            "created_at": now,
            "kind": {
                "type": "subagent_activity",
                "activity": "updated",
                "agent": {
                    "session_id": child_id,
                    "parent_session_id": session_id,
                    "task_name": "worker",
                    "status": "running",
                    "provider": "codex",
                    "cwd": ".",
                    "created_at": now,
                    "updated_at": now
                },
                "event": {
                    "id": Uuid::new_v4(),
                    "session_id": child_id,
                    "sequence": 2,
                    "created_at": now,
                    "kind": {
                        "type": "future_child_event",
                        "detail": "ok"
                    }
                }
            }
        });
        let nested: SessionEvent = serde_json::from_value(nested_json.clone()).unwrap();
        match &nested.kind {
            SessionEventKind::SubagentActivity {
                event: Some(child), ..
            } => match &child.kind {
                SessionEventKind::Unknown { event_type, .. } => {
                    assert_eq!(event_type, "future_child_event");
                }
                other => panic!("expected nested Unknown, got {other:?}"),
            },
            other => panic!("expected SubagentActivity, got {other:?}"),
        }
        let reencoded = serde_json::to_value(&nested).unwrap();
        assert_eq!(
            reencoded["kind"]["event"]["kind"]["type"],
            "future_child_event"
        );
        assert_eq!(reencoded["kind"]["event"]["kind"]["detail"], "ok");

        // Corruption guards: missing type, non-string type, and known type with missing fields must fail.
        assert!(serde_json::from_value::<SessionEventKind>(json!({})).is_err());
        assert!(serde_json::from_value::<SessionEventKind>(json!({"not": "an event"})).is_err());
        assert!(serde_json::from_value::<SessionEventKind>(json!({"type": 123})).is_err());
        assert!(
            serde_json::from_value::<SessionEventKind>(json!({"type": "turn_completed"})).is_err()
        );
    }

    #[test]
    fn journaled_capabilities_replay_after_a_capability_is_retired() {
        let effective: EffectiveCapabilities = serde_json::from_str(
            r#"{"active":["subagents","telemetry"],"inactive":[{"capability":"telemetry","reason":"disabled"},{"capability":"web_relay","reason":"requires cloud_sync"}]}"#,
        )
        .unwrap();

        assert_eq!(effective.active, vec![SessionCapability::Subagents]);
        assert_eq!(effective.inactive.len(), 1);
        assert_eq!(
            effective.inactive[0].capability,
            SessionCapability::WebRelay
        );
    }

    #[test]
    fn workflow_runtime_profiles_are_stable_and_user_selectable() {
        let profiles = [
            (WorkflowRuntime::Blu, "blu", "blu", ""),
            (WorkflowRuntime::Python, "python", "py", "python3"),
            (WorkflowRuntime::Ipython, "ipython", "py", "ipython"),
            (WorkflowRuntime::Javascript, "javascript", "js", "bun"),
            (WorkflowRuntime::Typescript, "typescript", "ts", "bun"),
        ];

        for (runtime, label, extension, command) in profiles {
            assert_eq!(runtime.label(), label);
            assert_eq!(runtime.source_extension(), extension);
            assert_eq!(runtime.default_command(), command);
            assert_eq!(runtime.is_embedded(), runtime == WorkflowRuntime::Blu);
            assert_eq!(serde_json::to_value(runtime).unwrap(), json!(label));
        }
        assert!(WorkflowRuntime::Blu.accepts_source_extension("blu"));
        assert!(WorkflowRuntime::Blu.accepts_source_extension("lua"));
        assert!(WorkflowRuntime::Blu.accepts_source_extension("LUAU"));
        assert!(!WorkflowRuntime::Blu.accepts_source_extension("js"));
    }

    #[test]
    fn models_resolve_back_to_the_provider_that_serves_them() {
        assert_eq!(
            CodingProvider::for_model("claude-fable-5-2"),
            Some(CodingProvider::Claude)
        );
        assert_eq!(
            CodingProvider::for_model("gpt-5.6-sol"),
            Some(CodingProvider::Codex)
        );
        assert_eq!(
            CodingProvider::for_model("openrouter/auto"),
            Some(CodingProvider::OpenRouter)
        );
        assert_eq!(CodingProvider::for_model("some/openrouter-model"), None);
        for &(model, _) in borg_provider::MUSE_MODELS {
            assert_eq!(CodingProvider::for_model(model), Some(CodingProvider::Muse));
        }
        assert_eq!(
            CodingProvider::for_model("opencode-go/kimi-k2.7-code"),
            Some(CodingProvider::OpenCode)
        );
        assert_eq!(
            CodingProvider::for_model("opencode-go/gpt-5.6-luna"),
            Some(CodingProvider::OpenCode)
        );
    }

    #[test]
    fn effective_capabilities_explain_dependency_inactivation() {
        let capabilities = SessionCapabilities {
            multiplayer: false,
            shared_work: true,
            presence: true,
            ..Default::default()
        };
        let effective = capabilities.effective();
        assert!(!effective.active.contains(&SessionCapability::Multiplayer));
        assert_eq!(
            effective
                .inactive
                .iter()
                .find(|item| item.capability == SessionCapability::SharedWork)
                .unwrap()
                .reason,
            "requires multiplayer"
        );
    }

    #[test]
    fn dependency_intersection_cannot_leave_dependent_flags_enabled() {
        let mut capabilities = SessionCapabilities {
            multiplayer: false,
            subagents: false,
            cloud_sync: false,
            shared_work: true,
            presence: true,
            autonomous_team: true,
            web_relay: true,
            ..Default::default()
        };

        capabilities.apply_dependency_intersection();

        assert!(!capabilities.shared_work);
        assert!(!capabilities.presence);
        assert!(!capabilities.autonomous_team);
        assert!(!capabilities.web_relay);
    }

    #[test]
    fn runtime_mcp_grants_are_in_memory_only_and_convert_to_provider_servers() {
        let context = RuntimeMcpContext {
            session_id: None,
            host_id: None,
            issued_at: None,
            expires_at: None,
            owner_id: Some("thread:owner".to_string()),
            allowed_scopes: vec!["documents.read".to_string()],
            user_id: Some("user".to_string()),
            external_servers: vec![RuntimeMcpServer {
                name: "workspace".to_string(),
                command: "borg-mcp".to_string(),
                args: vec!["serve".to_string()],
                env: [("BORG_TOKEN".to_string(), "secret".to_string())]
                    .into_iter()
                    .collect(),
                secret_refs: BTreeMap::new(),
                allowed_tools: vec!["mcp__workspace__read".to_string()],
            }],
            api_token: Some("short-lived".to_string()),
            api_token_ref: None,
        };
        let servers = context.provider_external_servers();
        assert_eq!(servers[0].name, "workspace");
        assert_eq!(servers[0].args, ["serve"]);

        let capabilities = SessionCapabilities {
            runtime_mcp_context: Some(context),
            ..Default::default()
        };
        let serialized = serde_json::to_value(capabilities).unwrap();
        assert!(serialized.get("runtime_mcp_context").is_none());
    }

    use super::*;

    #[test]
    fn goal_command_has_stable_cross_process_shape() {
        let session_id = Uuid::nil();
        let command = HostCommand::Goal {
            session_id,
            action: GoalAction::Set {
                objective: "Finish the remote CLI".to_string(),
                token_budget: Some(50_000),
            },
        };

        assert_eq!(
            serde_json::to_value(command).unwrap(),
            json!({
                "type": "goal",
                "session_id": session_id,
                "action": {
                    "type": "set",
                    "objective": "Finish the remote CLI",
                    "token_budget": 50_000
                }
            })
        );
    }

    #[test]
    fn workspace_attachment_fields_are_optional_for_legacy_host_payloads() {
        let capabilities: HostCapabilities = serde_json::from_value(json!({
            "protocol_version": 5,
            "providers": [],
            "roots": [],
            "can_launch": true
        }))
        .unwrap();
        assert!(capabilities.workspace_attachment.is_none());
        assert_eq!(
            capabilities.execution_profile,
            HostExecutionProfile::TrustedUser
        );

        let command: HostCommand = serde_json::from_value(json!({
            "type": "launch",
            "session_id": Uuid::new_v4(),
            "request": {
                "request_id": Uuid::new_v4(), "cwd": "/tmp", "provider": "codex",
                "model": null, "effort": null, "permission_mode": "manual",
                "name": null, "initial_prompt": null
            }
        }))
        .unwrap();
        assert!(matches!(
            command,
            HostCommand::Launch {
                attachment: None,
                ..
            }
        ));

        let attachment: WorkspaceAttachment = serde_json::from_value(json!({
            "workspace_id": Uuid::new_v4(),
            "participant_id": Uuid::new_v4(),
            "host_identity": null,
            "host_capabilities": null,
            "presence_lease": null,
            "approval_provenance": null,
            "reconnect_sync_cursors": null
        }))
        .unwrap();
        assert!(attachment.command_authority.is_none());
    }

    #[test]
    fn turn_completion_has_a_correlated_cross_process_shape() {
        let message_id = Uuid::nil();
        let event = SessionEventKind::TurnCompleted {
            message_id,
            provider_session_id: Some("provider-session".to_string()),
            final_text: "done".to_string(),
            error: None,
        };

        assert_eq!(
            serde_json::to_value(event).unwrap(),
            json!({
                "type": "turn_completed",
                "message_id": message_id,
                "provider_session_id": "provider-session",
                "final_text": "done",
                "error": null,
            })
        );
    }

    #[test]
    fn subagent_control_is_correlated_and_targets_the_parent_actor() {
        let parent_session_id = Uuid::nil();
        let request_id = Uuid::from_u128(1);
        let child_session_id = Uuid::from_u128(2);
        let command = HostCommand::Subagent {
            session_id: parent_session_id,
            action: SubagentAction::Interrupt {
                request_id,
                target: child_session_id.to_string(),
            },
        };

        assert_eq!(command.session_id(), Some(parent_session_id));
        assert_eq!(
            serde_json::to_value(command).unwrap(),
            json!({
                "type": "subagent",
                "session_id": parent_session_id,
                "action": {
                    "type": "interrupt",
                    "request_id": request_id,
                    "target": child_session_id.to_string(),
                }
            })
        );
    }

    #[test]
    fn child_configuration_control_has_a_correlated_speed_cross_process_shape() {
        let parent_session_id = Uuid::nil();
        let request_id = Uuid::from_u128(3);
        let command = HostCommand::Subagent {
            session_id: parent_session_id,
            action: SubagentAction::Configure {
                request_id,
                target: "/root/worker".into(),
                provider: Some(CodingProvider::Codex),
                model: Some("gpt-6-sol".into()),
                effort: Some("max".into()),
                fast: Some(true),
                ultrafast: Some(false),
            },
        };
        let wire = serde_json::to_value(&command).unwrap();
        assert_eq!(wire["action"]["type"], "configure");
        assert_eq!(wire["action"]["request_id"], request_id.to_string());
        assert_eq!(wire["action"]["target"], "/root/worker");
        assert_eq!(wire["action"]["provider"], "codex");
        assert_eq!(wire["action"]["model"], "gpt-6-sol");
        assert_eq!(wire["action"]["effort"], "max");
        assert_eq!(wire["action"]["fast"], true);
        assert_eq!(wire["action"]["ultrafast"], false);
        let mut legacy = wire.clone();
        legacy["action"].as_object_mut().unwrap().remove("fast");
        legacy["action"]
            .as_object_mut()
            .unwrap()
            .remove("ultrafast");
        assert!(matches!(
            serde_json::from_value::<HostCommand>(legacy).unwrap(),
            HostCommand::Subagent {
                action: SubagentAction::Configure {
                    fast: None,
                    ultrafast: None,
                    ..
                },
                ..
            }
        ));
        let decoded: HostCommand = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded.session_id(), Some(parent_session_id));
        assert!(matches!(
            decoded,
            HostCommand::Subagent {
                action: SubagentAction::Configure { request_id: id, .. },
                ..
            } if id == request_id
        ));
    }

    #[test]
    fn focused_child_prompt_preserves_human_input_identity_and_delivery() {
        let parent_session_id = Uuid::nil();
        let child_session_id = Uuid::from_u128(2);
        let request_id = Uuid::from_u128(3);
        let message_id = Uuid::from_u128(4);
        let command = HostCommand::Subagent {
            session_id: parent_session_id,
            action: SubagentAction::Prompt {
                request_id,
                target: child_session_id.to_string(),
                message_id,
                text: "inspect this directly".to_string(),
                attachments: vec![PathBuf::from("trace.txt")],
                delivery: PromptDelivery::Steer,
            },
        };

        assert_eq!(command.session_id(), Some(parent_session_id));
        assert_eq!(
            serde_json::to_value(command).unwrap(),
            json!({
                "type": "subagent",
                "session_id": parent_session_id,
                "action": {
                    "type": "prompt",
                    "request_id": request_id,
                    "target": child_session_id.to_string(),
                    "message_id": message_id,
                    "text": "inspect this directly",
                    "attachments": ["trace.txt"],
                    "delivery": "steer",
                }
            })
        );
    }

    #[test]
    fn response_language_has_stable_codes_and_accepts_cli_names() {
        let expected = [
            "auto", "en", "zh-Hans", "zh-Hant", "es", "pt-BR", "fr", "de", "ja", "ko", "ru", "ar",
        ];
        assert_eq!(ResponseLanguage::ALL.map(ResponseLanguage::code), expected);
        for (language, code) in ResponseLanguage::ALL.into_iter().zip(expected) {
            assert_eq!(serde_json::to_value(language).unwrap(), json!(code));
            assert_eq!(ResponseLanguage::parse(code), Some(language));
            assert_eq!(ResponseLanguage::parse(language.name()), Some(language));
        }
        assert_eq!(
            ResponseLanguage::parse("Brazilian Portuguese"),
            Some(ResponseLanguage::PortugueseBrazil)
        );
        assert_eq!(ResponseLanguage::parse("not-a-language"), None);
    }

    #[test]
    fn plan_update_treats_invented_item_labels_as_new_items() {
        let update: TodoItemUpdate = serde_json::from_value(json!({
            "id": "inventory",
            "content": "Inventory the workspace",
            "status": "in_progress"
        }))
        .unwrap();

        assert_eq!(update.id, None);
        assert_eq!(update.content, "Inventory the workspace");
        assert_eq!(update.status, PlanItemStatus::InProgress);
    }

    #[test]
    fn plan_update_accepts_common_provider_item_aliases() {
        let update: TodoItemUpdate = serde_json::from_value(json!({
            "step": "Run the release checks",
            "status": "in-progress"
        }))
        .unwrap();

        assert_eq!(update.content, "Run the release checks");
        assert_eq!(update.status, PlanItemStatus::InProgress);
    }

    #[test]
    fn launch_session_accepts_legacy_payload_without_extension_skill_roots() {
        let launch: LaunchSession = serde_json::from_value(json!({
            "request_id": Uuid::nil(), "cwd": "/workspace", "provider": "codex",
            "model": null, "effort": null, "permission_mode": "manual",
            "name": null, "initial_prompt": null
        }))
        .unwrap();
        assert!(launch.extension_skill_roots.is_empty());
        assert!(
            serde_json::to_value(&launch)
                .unwrap()
                .get("extension_skill_roots")
                .is_none()
        );
    }

    #[test]
    fn billing_label_prefers_the_reported_plan_tier() {
        let mut capability = ProviderCapability {
            provider: CodingProvider::Claude,
            installed: true,
            version: None,
            authenticated: true,
            auth_detail: None,
            auth_methods: vec![ProviderAuthMethod::Subscription],
            can_spawn: true,
            usage: None,
            billing: Some(BillingLane::Subscription),
            accounts: Vec::new(),
            account_strategy: None,
        };
        assert_eq!(capability.billing_label().as_deref(), Some("sub"));
        capability.usage = Some(ProviderUsage {
            availability: ProviderUsageAvailability::Available,
            windows: Vec::new(),
            detail: None,
            plan: Some(" Max ".to_string()),
            banked_reset_count: 0,
            banked_resets: Vec::new(),
        });
        assert_eq!(capability.billing_label().as_deref(), Some("max sub"));
        capability.provider = CodingProvider::Codex;
        for (reported, expected) in [
            ("Pro_100", "pro 100"),
            (" PRO-200 ", "pro 200"),
            ("Pro 500", "pro 500"),
            ("pro100", "pro 100"),
            ("Pro", "pro sub"),
            ("", "sub"),
            ("pro_300", "pro_300 sub"),
        ] {
            capability.usage.as_mut().unwrap().plan = Some(reported.to_string());
            assert_eq!(capability.billing_label().as_deref(), Some(expected));
        }
        capability.provider = CodingProvider::Gemini;
        capability.usage.as_mut().unwrap().plan = Some("Google AI Pro".to_string());
        assert_eq!(capability.billing_label().as_deref(), Some("pro sub"));
        capability.billing = Some(BillingLane::Endpoint);
        assert_eq!(capability.billing_label().as_deref(), Some("endpoint"));
        assert_eq!(ProviderAuthMethod::ApiKey.label(), "api key");
        capability.billing = Some(BillingLane::ApiKey);
        assert_eq!(capability.billing_label().as_deref(), Some("api"));
        capability.billing = None;
        assert_eq!(capability.billing_label(), None);
    }

    #[test]
    fn provider_prompt_exposes_safe_auth_and_spawn_state_without_secrets() {
        let secret = "sk-do-not-render";
        let prompt = provider_capabilities_prompt(&[
            ProviderCapability {
                provider: CodingProvider::Codex,
                installed: true,
                version: Some("test".to_string()),
                authenticated: true,
                auth_detail: Some("Codex subscription authenticated".to_string()),
                auth_methods: vec![ProviderAuthMethod::Subscription],
                can_spawn: true,
                usage: Some(ProviderUsage {
                    availability: ProviderUsageAvailability::Available,
                    windows: vec![ProviderUsageWindow {
                        label: "Weekly".to_string(),
                        used_percent: 48,
                        resets_at: None,
                        global: true,
                    }],
                    detail: None,
                    plan: None,
                    banked_reset_count: 0,
                    banked_resets: Vec::new(),
                }),
                billing: Some(BillingLane::Subscription),
                accounts: Vec::new(),
                account_strategy: None,
            },
            ProviderCapability {
                provider: CodingProvider::OpenRouter,
                installed: true,
                version: Some("test".to_string()),
                authenticated: true,
                auth_detail: Some(format!("API key configured: {secret}")),
                auth_methods: vec![ProviderAuthMethod::ApiKey],
                can_spawn: true,
                usage: None,
                billing: Some(BillingLane::ApiKey),
                accounts: Vec::new(),
                account_strategy: None,
            },
            ProviderCapability {
                provider: CodingProvider::Claude,
                installed: true,
                version: Some("test".to_string()),
                authenticated: true,
                auth_detail: Some("Claude subscription authenticated".to_string()),
                auth_methods: vec![ProviderAuthMethod::Subscription],
                can_spawn: false,
                usage: Some(ProviderUsage {
                    availability: ProviderUsageAvailability::Exhausted,
                    windows: vec![ProviderUsageWindow {
                        label: "5-hour".to_string(),
                        used_percent: 100,
                        resets_at: None,
                        global: true,
                    }],
                    detail: Some("Claude subscription usage is exhausted".to_string()),
                    plan: None,
                    banked_reset_count: 0,
                    banked_resets: Vec::new(),
                }),
                billing: Some(BillingLane::Subscription),
                accounts: Vec::new(),
                account_strategy: None,
            },
        ]);
        assert!(prompt.contains("Codex: READY"));
        assert!(prompt.contains("subscription"));
        assert!(prompt.contains("Weekly 52% left"));
        assert!(prompt.contains("OpenRouter: READY"));
        assert!(prompt.contains("api key"));
        assert!(prompt.contains("Claude: NOT READY (usage exhausted)"));
        assert!(prompt.contains("5-hour 0% left"));
        assert!(!prompt.contains(secret));
    }

    // An agent decides which subscription to spend only from this prompt: it
    // must name every connected login, mark the active one, and carry each
    // login's remaining quota and reset time.
    #[test]
    fn provider_prompt_names_each_subscription_account_with_its_reset() {
        let reset = DateTime::parse_from_rfc3339("2026-11-07T04:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let prompt = provider_capabilities_prompt(&[ProviderCapability {
            provider: CodingProvider::Claude,
            installed: true,
            version: None,
            authenticated: true,
            auth_detail: None,
            auth_methods: vec![ProviderAuthMethod::Subscription],
            can_spawn: true,
            usage: None,
            billing: Some(BillingLane::Subscription),
            accounts: vec![
                ProviderAccount {
                    name: "personal".to_string(),
                    active: false,
                    plan: Some("pro".to_string()),
                    usage: None,
                    detail: Some("quota unreadable".to_string()),
                },
                ProviderAccount {
                    name: "work".to_string(),
                    active: true,
                    plan: Some("max".to_string()),
                    usage: Some(ProviderUsage {
                        availability: ProviderUsageAvailability::Available,
                        windows: vec![ProviderUsageWindow {
                            label: "5-hour".to_string(),
                            used_percent: 40,
                            resets_at: Some(reset),
                            global: true,
                        }],
                        detail: None,
                        plan: Some("max".to_string()),
                        banked_reset_count: 0,
                        banked_resets: Vec::new(),
                    }),
                    detail: None,
                },
            ],
            account_strategy: Some(AccountStrategy::Drain),
        }]);
        assert!(prompt.contains(
            "accounts: personal [idle] quota unreadable | work [active] usage available: 5-hour 60% left (resets 2026-11-07T04:30:00+00:00)"
        ));
        assert!(prompt.contains("select_provider_account"));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct HostCommandEnvelope {
    pub id: Uuid,
    pub sequence: u64,
    pub created_at: DateTime<Utc>,
    /// Ephemeral server-issued lease fence. It is absent for commands created
    /// before claim fencing was introduced and is never part of command
    /// semantics themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_token: Option<Uuid>,
    pub command: HostCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct HostHeartbeat {
    pub name: String,
    pub platform: String,
    pub hostname: String,
    pub capabilities: HostCapabilities,
    pub acknowledged_command_sequence: u64,
    /// Fence for the highest claimed command acknowledged by this host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledged_command_claim_token: Option<Uuid>,
    /// Renewable presence for sessions owned by this sender. Disjoint host and
    /// terminal senders must not clear one another's session leases.
    #[serde(default)]
    pub active_session_ids: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<RemoteHostIdentity>,
}

#[cfg(test)]
mod prompt_replacement_compatibility_tests {
    use super::*;

    // An old owner must reject replacement, never silently withdraw without sending.
    #[test]
    fn replacement_is_not_an_ordinary_recall_on_old_owners() {
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OldCommand {
            RecallQueuedPrompt {
                #[serde(rename = "session_id")]
                _session_id: Uuid,
            },
        }
        let command = HostCommand::ReplaceRecalledPrompt {
            session_id: Uuid::new_v4(),
            replacement: PromptRecallReplacement {
                originals: vec![Uuid::new_v4()],
                known_attachment_originals: Vec::new(),
                message_id: Uuid::new_v4(),
                text: "edited".into(),
                attachments: Vec::new(),
                delivery: PromptDelivery::Steer,
            },
        };
        let ordinary = serde_json::to_value(HostCommand::RecallQueuedPrompt {
            session_id: Uuid::new_v4(),
            message_id: None,
        })
        .unwrap();
        assert!(serde_json::from_value::<OldCommand>(ordinary).is_ok());
        let encoded = serde_json::to_value(command).unwrap();
        assert!(serde_json::from_value::<OldCommand>(encoded.clone()).is_err());
        assert!(matches!(
            serde_json::from_value::<HostCommand>(encoded).unwrap(),
            HostCommand::ReplaceRecalledPrompt { .. }
        ));
    }
}

#[cfg(test)]
mod reasoning_journal_compatibility {
    use super::*;

    // Existing persisted unit/struct variants must survive the additive migration.
    #[test]
    fn legacy_reasoning_events_keep_their_json_shape() {
        for json in [
            serde_json::json!({"type":"reasoning_text_delta", "delta":"fragment"}),
            serde_json::json!({"type":"reasoning_delta", "text":"snapshot"}),
            serde_json::json!({"type":"reasoning_completed"}),
        ] {
            let event: SessionEventKind = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(serde_json::to_value(event).unwrap(), json);
        }
    }
}
