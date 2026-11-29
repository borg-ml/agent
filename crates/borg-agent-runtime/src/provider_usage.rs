//! Provider subscription-usage probing, split out of `host` so the agent
//! runtime (session/subagents) can refresh capability usage without depending
//! on the transport/enrollment layer. Keeping it here also breaks the module
//! cycle that blocked extracting the runtime into its own crate.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

use chrono::{DateTime, Utc};

use borg_provider::key_accounts::KeyLane;

use crate::{
    CodingProvider, ProviderAccount, ProviderAuthMethod, ProviderBankedReset, ProviderCapability,
    ProviderUsage, ProviderUsageAvailability, ProviderUsageWindow,
};

pub const PROVIDER_CAPABILITIES_CACHE_TTL: Duration = Duration::from_secs(5);

type ProviderUsageCache = HashMap<CodingProvider, (Instant, Option<ProviderUsage>)>;

pub static PROVIDER_USAGE_CACHE: OnceLock<Mutex<ProviderUsageCache>> = OnceLock::new();

/// How long one `claude auth status` login read is shared. Every session runs
/// a capability refresh loop every few seconds; without this, each loop
/// spawned its own heavy Claude CLI process, which on a host with dozens of
/// sessions kept several cores busy permanently.
pub const CLAUDE_LOGIN_STATUS_CACHE_TTL: Duration = Duration::from_secs(60);

static CLAUDE_LOGIN_STATUS_CACHE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();

/// Process-wide, single-flight cached Claude login read. Holding the async
/// mutex across the probe makes concurrent refreshes wait for one process
/// instead of each spawning their own. A failed read is not cached, so the
/// caller keeps its last admitted state and the next refresh retries.
async fn cached_claude_subscription_status() -> Option<bool> {
    let cache = CLAUDE_LOGIN_STATUS_CACHE.get_or_init(|| Mutex::new(None));
    let mut slot = cache.lock().await;
    if let Some((read_at, authenticated)) = *slot
        && read_at.elapsed() < CLAUDE_LOGIN_STATUS_CACHE_TTL
    {
        return Some(authenticated);
    }
    let authenticated = borg_provider::provider::read_claude_subscription_status()
        .await
        .ok()?;
    *slot = Some((Instant::now(), authenticated));
    Some(authenticated)
}

/// Forget everything derived from a provider's login state. Call it after any
/// login completes: otherwise the next capability refresh still reads the
/// pre-login "not authenticated" answer, for up to the status TTL, and the
/// connection looks like it failed.
pub async fn clear_login_dependent_usage_caches() {
    if let Some(cache) = PROVIDER_USAGE_CACHE.get() {
        cache.lock().await.clear();
    }
    if let Some(cache) = PROVIDER_ACCOUNT_USAGE_CACHE.get() {
        cache.lock().await.clear();
    }
    if let Some(cache) = CLAUDE_LOGIN_STATUS_CACHE.get() {
        *cache.lock().await = None;
    }
    if let Some(cache) = SESSION_CAPABILITY_REFRESH.get() {
        *cache.lock().await = None;
    }
}

/// How long one session's periodic capability refresh serves the others.
/// Every session refreshes every few seconds; done per session, a host with
/// a hundred idle agents re-read the same credential files dozens of times a
/// second.
const SESSION_CAPABILITY_REFRESH_TTL: Duration = Duration::from_secs(2);

type SessionCapabilityRefresh = Option<(Instant, Vec<ProviderCapability>, Vec<ProviderCapability>)>;

static SESSION_CAPABILITY_REFRESH: OnceLock<Mutex<SessionCapabilityRefresh>> = OnceLock::new();

/// The periodic session refresh, single-flight and shared by sessions that
/// pass the same capabilities. Explicit snapshots keep calling
/// [`refresh_provider_capability_usage`] directly.
pub async fn refresh_session_provider_capabilities(
    capabilities: &[ProviderCapability],
) -> Vec<ProviderCapability> {
    let cache = SESSION_CAPABILITY_REFRESH.get_or_init(|| Mutex::new(None));
    let mut slot = cache.lock().await;
    if let Some((refreshed_at, input, output)) = &*slot
        && refreshed_at.elapsed() < SESSION_CAPABILITY_REFRESH_TTL
        && input.as_slice() == capabilities
    {
        return output.clone();
    }
    let mut output = refresh_provider_capability_usage(capabilities).await;
    round_reset_times(&mut output);
    *slot = Some((Instant::now(), capabilities.to_vec(), output.clone()));
    output
}

/// Reset times are derived as "now plus the seconds remaining", so they drift
/// by a fraction of a second on every probe. Sessions journal a capability
/// snapshot whenever it changes and probe every few seconds, so that drift
/// alone wrote ~2.3 million snapshots (2.7 GB) into one store. Readers show
/// minutes at most; rounding to the nearest one keeps real changes only.
fn round_reset_times(capabilities: &mut [ProviderCapability]) {
    fn round(usage: &mut Option<crate::ProviderUsage>) {
        for window in usage.iter_mut().flat_map(|usage| usage.windows.iter_mut()) {
            if let Some(resets_at) = window.resets_at {
                let seconds = (resets_at.timestamp() + 30).div_euclid(60) * 60;
                window.resets_at = chrono::DateTime::from_timestamp(seconds, 0);
            }
        }
    }
    for capability in capabilities {
        round(&mut capability.usage);
        for account in &mut capability.accounts {
            round(&mut account.usage);
        }
    }
}

pub async fn refresh_provider_capability_usage(
    capabilities: &[ProviderCapability],
) -> Vec<ProviderCapability> {
    let mut capabilities = capabilities.to_vec();
    for capability in &mut capabilities {
        if capability.provider == CodingProvider::Claude {
            // The billing choice can change after the startup snapshot.
            if borg_provider::credentials::claude_uses_api_key() {
                let key = borg_provider::credentials::api_key(
                    borg_provider::credentials::ApiKeyCredential::Anthropic,
                )
                .is_some();
                capability.billing = key.then_some(crate::BillingLane::ApiKey);
                capability.usage = None;
                capability.authenticated = key;
                capability
                    .auth_methods
                    .retain(|method| *method != ProviderAuthMethod::Subscription);
                continue;
            }
            if capability.billing == Some(crate::BillingLane::ApiKey) {
                capability.billing = None;
            }
        }
        if capability.provider == CodingProvider::Claude
            && capability.installed
            && !matches!(
                capability.billing,
                Some(crate::BillingLane::ApiKey | crate::BillingLane::Endpoint)
            )
        {
            // Login can change after this session's startup snapshot. A failed
            // read is not proof of logout; retain the last admitted state.
            if let Some(authenticated) = cached_claude_subscription_status().await {
                apply_claude_subscription_status(capability, authenticated);
            }
        }
        if capability.provider == CodingProvider::OpenCode
            && borg_provider::credentials::opencode_go_api_key().is_some()
        {
            capability.billing = Some(crate::BillingLane::Subscription);
            capability.authenticated = true;
            capability.can_spawn = capability.installed;
            if !capability
                .auth_methods
                .contains(&ProviderAuthMethod::Subscription)
            {
                capability
                    .auth_methods
                    .push(ProviderAuthMethod::Subscription);
            }
        }
        if capability.provider == CodingProvider::Codex {
            if borg_provider::credentials::openai_uses_api_key() {
                capability.billing = Some(crate::BillingLane::ApiKey);
                capability.usage = None;
                capability
                    .auth_methods
                    .retain(|method| *method != ProviderAuthMethod::Subscription);
                if borg_provider::credentials::openai_api_key().is_some() {
                    if !capability
                        .auth_methods
                        .contains(&ProviderAuthMethod::ApiKey)
                    {
                        capability.auth_methods.push(ProviderAuthMethod::ApiKey);
                    }
                    capability.authenticated = true;
                } else {
                    capability.auth_methods.clear();
                    capability.authenticated = false;
                }
            } else {
                let authenticated = borg_provider::provider::read_codex_subscription_status()
                    .await
                    .unwrap_or(
                        capability.authenticated
                            && capability.billing == Some(crate::BillingLane::Subscription),
                    );
                capability.billing = Some(crate::BillingLane::Subscription);
                capability.authenticated = authenticated;
                if authenticated
                    && !capability
                        .auth_methods
                        .contains(&ProviderAuthMethod::Subscription)
                {
                    capability
                        .auth_methods
                        .push(ProviderAuthMethod::Subscription);
                } else if !authenticated {
                    capability
                        .auth_methods
                        .retain(|method| *method != ProviderAuthMethod::Subscription);
                    capability.usage = None;
                }
            }
        }
    }
    let has_subscription = |provider| {
        capabilities.iter().any(|capability| {
            capability.provider == provider
                && capability
                    .auth_methods
                    .contains(&ProviderAuthMethod::Subscription)
        })
    };
    let codex = async {
        if has_subscription(CodingProvider::Codex) {
            probe_provider_usage(CodingProvider::Codex).await
        } else {
            None
        }
    };
    let claude = async {
        if has_subscription(CodingProvider::Claude) {
            probe_provider_usage(CodingProvider::Claude).await
        } else {
            None
        }
    };
    let gemini = async {
        if has_subscription(CodingProvider::Gemini) {
            probe_provider_usage(CodingProvider::Gemini).await
        } else {
            None
        }
    };
    let opencode = async {
        if has_subscription(CodingProvider::OpenCode) {
            probe_provider_usage(CodingProvider::OpenCode).await
        } else {
            None
        }
    };
    let (codex, claude, gemini, opencode) = tokio::join!(codex, claude, gemini, opencode);
    // Account rows are read after the provider probes above so Claude's usage
    // endpoint is asked once per interval rather than once per row, and so a
    // connected login is still described when the selected one is unusable.
    let codex_accounts = subscription_accounts(CodingProvider::Codex).await;
    let claude_accounts = subscription_accounts(CodingProvider::Claude).await;
    let gemini_accounts = subscription_accounts(CodingProvider::Gemini).await;
    let mut capabilities: Vec<ProviderCapability> = capabilities
        .iter()
        .cloned()
        .map(|mut capability| {
            let usage = match capability.provider {
                CodingProvider::Codex => codex.clone(),
                CodingProvider::Claude => claude.clone(),
                CodingProvider::Gemini => gemini.clone(),
                CodingProvider::OpenCode => opencode.clone(),
                _ => return capability,
            };
            if capability.billing == Some(crate::BillingLane::ApiKey) {
                capability.usage = None;
            } else if usage.is_some() {
                capability.usage = usage;
            }
            let accounts: &[ProviderAccount] = match capability.provider {
                CodingProvider::Codex => &codex_accounts,
                CodingProvider::Claude => &claude_accounts,
                CodingProvider::Gemini => &gemini_accounts,
                _ => &[],
            };
            attach_account_usage(&mut capability, accounts);
            apply_spawn_admission(&mut capability);
            capability
        })
        .collect();
    // Key-billed plans (OpenCode Go, GLM, Kimi, Qwen) keep their logins as
    // named keys rather than authorities, so they are read here instead of
    // being probed per path. A lane with an allowance endpoint reports it per
    // key; a plan that publishes none says so rather than showing zeroes.
    for capability in &mut capabilities {
        if matches!(
            capability.provider,
            CodingProvider::OpenCode
                | CodingProvider::Glm
                | CodingProvider::Kimi
                | CodingProvider::Qwen
        ) && capability.billing != Some(crate::BillingLane::Endpoint)
        {
            let accounts = account_rows(capability.provider, true).await;
            attach_account_usage(capability, &accounts);
        }
    }
    capabilities
}

// Codex's reported allowance excludes subscription credit-backed capacity.
// Keep usage visible, but let the selected provider route decide whether an
// authenticated request can be funded; never select another billing lane here.
fn apply_spawn_admission(capability: &mut ProviderCapability) {
    let quota_blocks = capability.provider != CodingProvider::Codex
        && capability
            .usage
            .as_ref()
            .is_some_and(|usage| usage.availability == ProviderUsageAvailability::Exhausted)
        && !matches!(
            capability.billing,
            Some(crate::BillingLane::ApiKey | crate::BillingLane::Endpoint)
        );
    // OpenCode Go remains provider-ready when its paid allowance is exhausted:
    // free models do not consume that allowance. Model-specific callers use
    // provider_model_can_spawn to keep paid models blocked.
    capability.can_spawn = capability.installed
        && capability.authenticated
        && (!quota_blocks || capability.provider == CodingProvider::OpenCode);
    if capability.provider == CodingProvider::Claude
        && capability.billing == Some(crate::BillingLane::Subscription)
        && borg_provider::provider::claude_native_account_verification_failed_recently()
            .unwrap_or(false)
    {
        hold_unverified_claude_transport(capability);
    }
}

pub(crate) fn provider_model_can_spawn(
    capability: &ProviderCapability,
    model: Option<&str>,
) -> bool {
    if !capability.installed || !capability.authenticated {
        return false;
    }
    let quota_blocks = capability.provider != CodingProvider::Codex
        && capability
            .usage
            .as_ref()
            .is_some_and(|usage| usage.availability == ProviderUsageAvailability::Exhausted)
        && !matches!(
            capability.billing,
            Some(crate::BillingLane::ApiKey | crate::BillingLane::Endpoint)
        );
    if quota_blocks && capability.provider == CodingProvider::OpenCode {
        return model.is_some_and(borg_provider::provider::opencode_model::is_free_go_model);
    }
    capability.can_spawn
}

fn hold_unverified_claude_transport(capability: &mut ProviderCapability) {
    if capability.provider == CodingProvider::Claude
        && capability.billing == Some(crate::BillingLane::Subscription)
    {
        capability.can_spawn = false;
        capability.auth_detail =
            Some("Claude login present; native model account verification unavailable".to_string());
    }
}

async fn probe_provider_usage(provider: CodingProvider) -> Option<ProviderUsage> {
    let cache = PROVIDER_USAGE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((probed_at, usage)) = cache.lock().await.get(&provider)
        && probed_at.elapsed() < Duration::from_secs(60)
    {
        return usage.clone();
    }
    let usage = match provider {
        CodingProvider::Codex => borg_provider::provider::read_codex_account_rate_limits(None)
            .await
            .ok()
            .map(codex_provider_usage),
        CodingProvider::Claude => {
            borg_provider::provider::read_claude_account_rate_limits(None, false)
                .await
                .ok()
                .map(claude_provider_usage)
        }
        CodingProvider::Gemini => borg_provider::gemini_subscription::quota(None)
            .await
            .ok()
            .map(gemini_provider_usage),
        CodingProvider::OpenCode => match selected_key_account(KeyLane::OpenCodeGo) {
            Some(key) => borg_provider::provider::opencode_model::usage(&key)
                .await
                .ok()
                .map(opencode_provider_usage),
            None => None,
        },
        _ => None,
    };
    cache
        .lock()
        .await
        .insert(provider, (Instant::now(), usage.clone()));
    usage
}

/// Publish connected accounts on a subscription capability. A login that
/// answers keeps the provider admitted even when the selected login's own read
/// failed, because the agent can still see every account and switch to one
/// with capacity. API-key lanes own no subscription accounts.
fn attach_account_usage(capability: &mut ProviderCapability, accounts: &[ProviderAccount]) {
    if accounts.is_empty() || capability.billing == Some(crate::BillingLane::ApiKey) {
        return;
    }
    capability.authenticated |= accounts.iter().any(|account| account.usage.is_some());
    capability.account_strategy = subscription_lane(capability.provider)
        .map(|lane| borg_provider::subscriptions::strategy(lane).into());
    capability.accounts = accounts.to_vec();
}

/// The subscription lane a provider bills subscriptions against. API-key-only
/// providers have none, and a login lane switched to API-key billing reports
/// none either.
pub fn subscription_lane(provider: CodingProvider) -> Option<borg_provider::subscriptions::Lane> {
    use borg_provider::subscriptions::Lane;
    Some(match provider {
        CodingProvider::Claude if !borg_provider::credentials::claude_uses_api_key() => {
            Lane::Claude
        }
        CodingProvider::Codex if !borg_provider::credentials::openai_uses_api_key() => Lane::Codex,
        CodingProvider::Gemini => Lane::Gemini,
        CodingProvider::OpenCode => Lane::OpenCode,
        CodingProvider::Glm => Lane::Glm,
        CodingProvider::Kimi => Lane::Kimi,
        CodingProvider::Qwen => Lane::Qwen,
        _ => return None,
    })
}

/// The provider a lane's logins bill against.
pub fn lane_provider(lane: borg_provider::subscriptions::Lane) -> CodingProvider {
    use borg_provider::subscriptions::Lane;
    match lane {
        Lane::Claude => CodingProvider::Claude,
        Lane::Codex => CodingProvider::Codex,
        Lane::Gemini => CodingProvider::Gemini,
        Lane::OpenCode => CodingProvider::OpenCode,
        Lane::Glm => CodingProvider::Glm,
        Lane::Kimi => CodingProvider::Kimi,
        Lane::Qwen => CodingProvider::Qwen,
        Lane::OpenRouter => CodingProvider::OpenRouter,
        Lane::Vercel => CodingProvider::Vercel,
        Lane::Grok => CodingProvider::Grok,
        Lane::Muse => CodingProvider::Muse,
    }
}

/// The lane that keeps `provider`'s logins. The Anthropic API provider spends
/// the API keys kept on the Claude lane.
pub fn provider_lane(provider: CodingProvider) -> Option<borg_provider::subscriptions::Lane> {
    if provider == CodingProvider::Anthropic {
        return Some(borg_provider::subscriptions::Lane::Claude);
    }
    borg_provider::subscriptions::Lane::ALL
        .into_iter()
        .find(|lane| lane_provider(*lane) == provider)
}

/// How long one account's usage read is shared by every capability refresh.
const ACCOUNT_USAGE_TTL: Duration = Duration::from_secs(60);

#[derive(Clone)]
struct AccountProbe {
    usage: Option<ProviderUsage>,
    detail: Option<String>,
}

type AccountUsageCache = HashMap<(CodingProvider, String), (Instant, AccountProbe)>;

static PROVIDER_ACCOUNT_USAGE_CACHE: OnceLock<Mutex<AccountUsageCache>> = OnceLock::new();

/// Connected subscriptions for `provider`, each with its own usage and reset
/// times. A selected API-key lane reports none: probing one there would
/// suggest a switch that does not exist, and switching lanes is never
/// implicit.
pub async fn subscription_accounts(provider: CodingProvider) -> Vec<ProviderAccount> {
    account_rows(provider, true).await
}

/// The same rows, but only from quota reads that already happened. A turn
/// must not wait on a provider round trip before it can start, so automatic
/// switching uses this warm view and simply keeps the current login when a
/// quota read has not completed yet.
pub async fn cached_subscription_accounts(provider: CodingProvider) -> Vec<ProviderAccount> {
    account_rows(provider, false).await
}

async fn account_rows(provider: CodingProvider, probe: bool) -> Vec<ProviderAccount> {
    let Some(lane) = subscription_lane(provider) else {
        return Vec::new();
    };
    let accounts = borg_provider::subscriptions::accounts(lane)
        .await
        .unwrap_or_default();
    let mut rows = Vec::with_capacity(accounts.len());
    for account in accounts {
        let probe = account_probe(provider, &account, probe).await;
        rows.push(ProviderAccount {
            name: account.name,
            active: account.active,
            plan: probe.usage.as_ref().and_then(|usage| usage.plan.clone()),
            usage: probe.usage,
            detail: probe.detail,
        });
    }
    rows
}

async fn account_probe(
    provider: CodingProvider,
    account: &borg_provider::subscriptions::Account,
    probe: bool,
) -> AccountProbe {
    let cache = PROVIDER_ACCOUNT_USAGE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    // A login is identified by its authority file, or by its name when the
    // subscription is a key rather than an authority.
    let key = (
        provider,
        account
            .path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| format!("key:{}", account.name)),
    );
    if let Some((probed_at, probe)) = cache.lock().await.get(&key)
        && probed_at.elapsed() < ACCOUNT_USAGE_TTL
    {
        return probe.clone();
    }
    if !probe {
        return AccountProbe {
            usage: None,
            detail: Some("quota has not been read yet".to_string()),
        };
    }
    let probe = match (provider, account.path.as_ref()) {
        (CodingProvider::Claude, Some(path)) => {
            borg_provider::provider::read_claude_account_rate_limits(Some(path), false)
                .await
                .map(claude_provider_usage)
        }
        (CodingProvider::Codex, Some(path)) => {
            borg_provider::provider::read_codex_account_rate_limits(Some(path.clone()))
                .await
                .map(codex_provider_usage)
        }
        (CodingProvider::Gemini, Some(path)) => {
            borg_provider::gemini_subscription::quota(Some(path.clone()))
                .await
                .map(gemini_provider_usage)
        }
        // The Go plan reports an allowance against the key itself, so every
        // named login answers for its own windows.
        (CodingProvider::OpenCode, _) => {
            let Some(key) = borg_provider::key_accounts::key(KeyLane::OpenCodeGo, &account.name)
            else {
                return AccountProbe {
                    usage: None,
                    detail: Some("this login's key is no longer readable".to_string()),
                };
            };
            borg_provider::provider::opencode_model::usage(&key)
                .await
                .map(opencode_provider_usage)
        }
        // GLM, Kimi and Qwen publish no per-key allowance to a client, so their
        // rows carry the name and the selection and say why that is all.
        (CodingProvider::Glm | CodingProvider::Kimi | CodingProvider::Qwen, _) => {
            return AccountProbe {
                usage: None,
                detail: Some(
                    "this plan reports no quota; turns rotate between its logins".to_string(),
                ),
            };
        }
        _ => {
            return AccountProbe {
                usage: None,
                detail: Some("this provider has no subscription accounts".to_string()),
            };
        }
    };
    let probe = match probe {
        Ok(usage) => AccountProbe {
            usage: Some(usage),
            detail: None,
        },
        Err(error) => AccountProbe {
            usage: None,
            detail: Some(bounded_usage_error(&error)),
        },
    };
    cache
        .lock()
        .await
        .insert(key, (Instant::now(), probe.clone()));
    probe
}

/// Provider errors can quote request context; only one bounded line reaches a
/// journaled capability snapshot.
fn bounded_usage_error(error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    let first = text.lines().next().unwrap_or_default().trim();
    first.chars().take(160).collect()
}

fn map_banked_resets(
    summary: Option<borg_provider::banked_resets::BankedResetSummary>,
) -> (u32, Vec<ProviderBankedReset>) {
    let Some(summary) = summary else {
        return (0, Vec::new());
    };
    let resets = summary
        .resets
        .into_iter()
        .map(|reset| ProviderBankedReset {
            id: reset.id,
            label: reset.label,
            resets_left: reset.resets_left,
            expires_at: reset.expires_at,
            clears: reset.clears,
            usable_now: reset.usable_now,
            reason: reset.reason,
        })
        .collect();
    (summary.available_count, resets)
}

fn codex_provider_usage(limits: borg_provider::provider::CodexAccountRateLimits) -> ProviderUsage {
    let plan = limits.plan_type.clone();
    let (banked_reset_count, banked_resets) = map_banked_resets(limits.banked_resets);
    let windows = [limits.primary, limits.secondary]
        .into_iter()
        .flatten()
        .map(|window| ProviderUsageWindow {
            label: provider_usage_window_label(window.window_duration_mins),
            used_percent: window.used_percent,
            resets_at: window
                .resets_at
                .and_then(|timestamp| DateTime::<Utc>::from_timestamp(timestamp, 0)),
            global: true,
        })
        .collect::<Vec<_>>();
    let exhausted = windows.iter().any(|window| window.used_percent >= 100);
    ProviderUsage {
        availability: if exhausted {
            ProviderUsageAvailability::Exhausted
        } else {
            ProviderUsageAvailability::Available
        },
        windows,
        detail: exhausted.then(|| "Codex subscription usage is exhausted".to_string()),
        plan,
        banked_reset_count,
        banked_resets,
    }
}

fn claude_provider_usage(
    limits: borg_provider::provider::ClaudeAccountRateLimits,
) -> ProviderUsage {
    let plan = limits.subscription_type.clone();
    let (banked_reset_count, banked_resets) = map_banked_resets(limits.banked_resets);
    let exhausted = limits.rate_limits_available
        && limits
            .windows
            .iter()
            .any(|window| window.global && window.used_percent >= 100)
        && !limits.extra_usage_available;
    ProviderUsage {
        availability: if !limits.rate_limits_available {
            ProviderUsageAvailability::Unknown
        } else if exhausted {
            ProviderUsageAvailability::Exhausted
        } else {
            ProviderUsageAvailability::Available
        },
        windows: limits
            .windows
            .into_iter()
            .map(|window| ProviderUsageWindow {
                label: window.label,
                used_percent: window.used_percent,
                resets_at: window.resets_at,
                global: window.global,
            })
            .collect(),
        detail: if exhausted {
            Some("Claude subscription usage is exhausted".to_string())
        } else if limits.extra_usage_available {
            Some("Claude extra usage is available after plan limits".to_string())
        } else {
            None
        },
        plan,
        banked_reset_count,
        banked_resets,
    }
}

/// Gemini meters its shared model pool (5-hour and weekly) globally, plus any
/// separate per-model bucket such as Gemini 4 Argon. When global pool windows
/// are present, exhausting any global window exhausts the provider; when only
/// per-model fallback windows are reported, every model must be exhausted.
fn gemini_provider_usage(quota: borg_provider::gemini_subscription::Quota) -> ProviderUsage {
    let windows: Vec<ProviderUsageWindow> = quota
        .windows
        .into_iter()
        .filter_map(|window| {
            let remaining = window.remaining_fraction?;
            let used_percent = (100.0 - remaining * 100.0).round().clamp(0.0, 100.0) as u8;
            Some(ProviderUsageWindow {
                label: window.label,
                used_percent,
                resets_at: window.resets_at,
                global: window.global,
            })
        })
        .collect();
    let has_global = windows.iter().any(|window| window.global);
    let exhausted = if has_global {
        windows
            .iter()
            .any(|window| window.global && window.used_percent >= 100)
    } else {
        !windows.is_empty() && windows.iter().all(|window| window.used_percent >= 100)
    };
    ProviderUsage {
        availability: if windows.is_empty() {
            ProviderUsageAvailability::Unknown
        } else if exhausted {
            ProviderUsageAvailability::Exhausted
        } else {
            ProviderUsageAvailability::Available
        },
        windows,
        detail: exhausted.then(|| "Gemini subscription usage is exhausted".to_string()),
        plan: quota.tier,
        banked_reset_count: 0,
        banked_resets: Vec::new(),
    }
}

/// The key the next turn on `lane` spends: the selected named login, or the
/// lane's single legacy key when no login was ever selected.
fn selected_key_account(lane: KeyLane) -> Option<String> {
    borg_provider::key_accounts::selected_key(lane)
        .or_else(|| borg_provider::credentials::api_key(lane.credential()))
}

/// The Go plan reports percentages already spent, one window per period, each
/// with its own reset. A window the plan is not serving blocks the provider:
/// the allowance is per subscription, not per model.
fn opencode_provider_usage(
    windows: Vec<borg_provider::provider::opencode_model::UsageWindow>,
) -> ProviderUsage {
    let exhausted = windows
        .iter()
        .any(|window| window.exhausted || window.used_percent >= 100);
    ProviderUsage {
        availability: if exhausted {
            ProviderUsageAvailability::Exhausted
        } else {
            ProviderUsageAvailability::Available
        },
        windows: windows
            .into_iter()
            .map(|window| ProviderUsageWindow {
                label: window.label.to_string(),
                used_percent: window.used_percent,
                resets_at: window.resets_at,
                global: true,
            })
            .collect(),
        detail: exhausted.then(|| "OpenCode Go subscription usage is exhausted".to_string()),
        plan: None,
        banked_reset_count: 0,
        banked_resets: Vec::new(),
    }
}

fn provider_usage_window_label(duration_mins: u64) -> String {
    match duration_mins {
        10_080 => "Weekly".to_string(),
        1_440 => "Daily".to_string(),
        300 => "5-hour".to_string(),
        60 => "Hourly".to_string(),
        mins if mins % 1_440 == 0 => format!("{}-day", mins / 1_440),
        mins if mins % 60 == 0 => format!("{}-hour", mins / 60),
        mins => format!("{mins}-minute"),
    }
}

/// Update only the subscription lane; never select a different paid route.
fn apply_claude_subscription_status(capability: &mut ProviderCapability, authenticated: bool) {
    if matches!(
        capability.billing,
        Some(crate::BillingLane::ApiKey | crate::BillingLane::Endpoint)
    ) {
        return;
    }
    capability.authenticated = authenticated;
    capability
        .auth_methods
        .retain(|method| *method != ProviderAuthMethod::Subscription);
    if authenticated {
        capability
            .auth_methods
            .push(ProviderAuthMethod::Subscription);
        capability.billing = Some(crate::BillingLane::Subscription);
        capability.auth_detail = Some("Claude subscription authenticated".to_string());
    } else {
        capability.billing = None;
        capability.auth_detail = None;
        capability.usage = None;
        capability.can_spawn = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A confirmed native startup refusal must not repeatedly admit zero-token
    // children merely because CLI login reports success; billing stays selected.
    #[test]
    fn unverified_claude_transport_holds_spawn_without_logout_or_billing_switch() {
        let mut capability = ProviderCapability {
            provider: CodingProvider::Claude,
            installed: true,
            version: None,
            authenticated: true,
            auth_detail: None,
            auth_methods: vec![ProviderAuthMethod::Subscription],
            can_spawn: true,
            usage: None,
            billing: Some(crate::BillingLane::Subscription),
            accounts: Vec::new(),
            account_strategy: None,
        };
        hold_unverified_claude_transport(&mut capability);
        assert!(!capability.can_spawn);
        assert!(capability.authenticated);
        assert_eq!(capability.billing, Some(crate::BillingLane::Subscription));
        assert_eq!(
            capability.auth_methods,
            vec![ProviderAuthMethod::Subscription]
        );
        capability.billing = Some(crate::BillingLane::ApiKey);
        capability.can_spawn = true;
        hold_unverified_claude_transport(&mut capability);
        assert!(capability.can_spawn);
        assert_eq!(capability.billing, Some(crate::BillingLane::ApiKey));
    }

    // Regression: an exhausted base allowance must not block credit-backed
    // Codex subscription attempts or silently switch them to API-key billing.
    #[test]
    fn exhausted_codex_allowance_does_not_veto_authenticated_credit_requests() {
        let mut capability = ProviderCapability {
            provider: CodingProvider::Codex,
            installed: true,
            version: None,
            authenticated: true,
            auth_detail: None,
            auth_methods: vec![ProviderAuthMethod::Subscription],
            can_spawn: false,
            usage: Some(ProviderUsage {
                availability: ProviderUsageAvailability::Exhausted,
                windows: Vec::new(),
                detail: Some("base allowance exhausted".into()),
                plan: None,
                banked_reset_count: 0,
                banked_resets: Vec::new(),
            }),
            billing: Some(crate::BillingLane::Subscription),
            accounts: Vec::new(),
            account_strategy: None,
        };
        apply_spawn_admission(&mut capability);
        assert!(capability.can_spawn);
        assert_eq!(capability.billing, Some(crate::BillingLane::Subscription));
        assert_eq!(
            capability.auth_methods,
            vec![ProviderAuthMethod::Subscription]
        );
        assert_eq!(
            capability.usage.as_ref().unwrap().availability,
            ProviderUsageAvailability::Exhausted
        );
        capability.authenticated = false;
        apply_spawn_admission(&mut capability);
        assert!(!capability.can_spawn);
        capability.authenticated = true;
        capability.installed = false;
        apply_spawn_admission(&mut capability);
        assert!(!capability.can_spawn);
        capability.installed = true;
        capability.provider = CodingProvider::Claude;
        apply_spawn_admission(&mut capability);
        assert!(!capability.can_spawn);
    }

    fn subscription_capability(provider: CodingProvider) -> ProviderCapability {
        ProviderCapability {
            provider,
            installed: true,
            version: None,
            authenticated: false,
            auth_detail: None,
            auth_methods: Vec::new(),
            can_spawn: false,
            usage: None,
            billing: Some(crate::BillingLane::Subscription),
            accounts: Vec::new(),
            account_strategy: None,
        }
    }

    fn account(name: &str, active: bool, used_percent: u8) -> ProviderAccount {
        ProviderAccount {
            name: name.to_string(),
            active,
            plan: None,
            usage: Some(ProviderUsage {
                availability: ProviderUsageAvailability::Available,
                windows: vec![ProviderUsageWindow {
                    label: "5-hour".to_string(),
                    used_percent,
                    resets_at: None,
                    global: true,
                }],
                detail: None,
                plan: None,
                banked_reset_count: 0,
                banked_resets: Vec::new(),
            }),
            detail: None,
        }
    }

    /// The Go plan reports its own allowance, so its windows drive admission
    /// like any other reported quota: a blocked or fully spent window stops new
    /// work on that login instead of letting a turn fail mid-flight.
    /// Gemini's shared 5-hour and weekly windows govern the provider globally,
    /// while a separate per-model window such as Gemini 4 Argon stays advisory
    /// so spending Argon alone does not mark the whole subscription exhausted.
    #[test]
    fn gemini_global_weekly_and_rolling_windows_gate_admission() {
        use borg_provider::gemini_subscription::{Quota, QuotaWindow};
        let window = |label: &str, remaining: f64, global: bool| QuotaWindow {
            label: label.to_string(),
            remaining_fraction: Some(remaining),
            resets_at: None,
            global,
        };

        // Model-scoped Argon exhausted while global 5-hour and Weekly still have headroom.
        let usage = gemini_provider_usage(Quota {
            tier: Some("Google AI Pro".to_string()),
            windows: vec![
                window("5-hour", 0.85, true),
                window("Weekly", 0.60, true),
                window("Weekly · Gemini 4 Argon", 0.0, false),
            ],
        });
        assert_eq!(usage.availability, ProviderUsageAvailability::Available);
        assert_eq!(usage.windows.len(), 3);
        assert!(usage.windows[0].global && usage.windows[1].global);
        assert!(!usage.windows[2].global);

        // Exhausting either global pool window marks Gemini exhausted and blocks admission.
        for exhausted_windows in [
            vec![window("5-hour", 0.0, true), window("Weekly", 0.60, true)],
            vec![window("5-hour", 0.85, true), window("Weekly", 0.0, true)],
        ] {
            let mut capability = subscription_capability(CodingProvider::Gemini);
            capability.authenticated = true;
            capability.can_spawn = true;
            capability.usage = Some(gemini_provider_usage(Quota {
                tier: Some("Google AI Pro".to_string()),
                windows: exhausted_windows,
            }));
            apply_spawn_admission(&mut capability);
            assert!(
                !capability.can_spawn,
                "an exhausted global Gemini window must not admit new work"
            );
        }
    }

    #[test]
    fn opencode_go_windows_reach_the_capability_and_gate_admission() {
        use borg_provider::provider::opencode_model::UsageWindow;
        let window = |label: &'static str, used_percent: u8, exhausted: bool| UsageWindow {
            label,
            used_percent,
            resets_at: None,
            exhausted,
        };
        let usage = opencode_provider_usage(vec![
            window("Rolling", 38, false),
            window("Weekly", 25, false),
            window("Monthly", 12, false),
        ]);
        assert_eq!(usage.availability, ProviderUsageAvailability::Available);
        assert_eq!(usage.windows.len(), 3);
        assert!(
            usage.windows.iter().all(|window| window.global),
            "the allowance is per subscription, not per model"
        );

        for exhausted_window in [window("Monthly", 100, false), window("Rolling", 38, true)] {
            let mut capability = subscription_capability(CodingProvider::OpenCode);
            capability.authenticated = true;
            capability.can_spawn = true;
            capability.usage = Some(opencode_provider_usage(vec![exhausted_window]));
            apply_spawn_admission(&mut capability);
            assert!(
                capability.can_spawn,
                "free Go models keep the provider admissible"
            );
            assert!(!provider_model_can_spawn(
                &capability,
                Some("opencode-go/deepseek-v4.1-flash"),
            ));
            assert!(provider_model_can_spawn(
                &capability,
                Some("opencode-go/hungerg-free"),
            ));
            assert!(
                capability
                    .usage
                    .as_ref()
                    .and_then(|usage| usage.detail.as_deref())
                    .is_some_and(|detail| detail.contains("exhausted")),
                "the row must say why it is blocked"
            );
        }
    }

    // The agent chooses an account from this snapshot: a login that answers
    // must both appear and keep the provider admissible when the selected one
    // is unusable, while an API-key lane must never advertise one.
    #[test]
    fn account_usage_reaches_the_snapshot_and_keeps_a_working_login_admitted() {
        let mut capability = subscription_capability(CodingProvider::Claude);
        attach_account_usage(
            &mut capability,
            &[account("work", true, 100), account("personal", false, 10)],
        );
        assert!(capability.authenticated);
        assert_eq!(
            capability
                .accounts
                .iter()
                .map(|account| (account.name.as_str(), account.active))
                .collect::<Vec<_>>(),
            [("work", true), ("personal", false)]
        );
        apply_spawn_admission(&mut capability);
        assert!(capability.can_spawn);

        let mut api_key = subscription_capability(CodingProvider::Codex);
        api_key.billing = Some(crate::BillingLane::ApiKey);
        attach_account_usage(&mut api_key, &[account("work", true, 10)]);
        assert!(api_key.accounts.is_empty());
        assert!(!api_key.authenticated);
    }

    #[test]
    fn fresh_claude_login_repairs_a_stale_admission_snapshot() {
        let mut capability = ProviderCapability {
            provider: CodingProvider::Claude,
            installed: true,
            version: None,
            authenticated: false,
            auth_detail: None,
            auth_methods: Vec::new(),
            can_spawn: false,
            usage: None,
            billing: None,
            accounts: Vec::new(),
            account_strategy: None,
        };
        apply_claude_subscription_status(&mut capability, true);
        assert!(capability.authenticated);
        assert_eq!(
            capability.auth_methods,
            vec![ProviderAuthMethod::Subscription]
        );
        assert_eq!(capability.billing, Some(crate::BillingLane::Subscription));
        apply_claude_subscription_status(&mut capability, false);
        assert!(!capability.authenticated);
        assert!(!capability.can_spawn);
        assert!(capability.auth_methods.is_empty());
        assert_eq!(capability.billing, None);
        for lane in [crate::BillingLane::ApiKey, crate::BillingLane::Endpoint] {
            capability.billing = Some(lane);
            capability.authenticated = true;
            apply_claude_subscription_status(&mut capability, false);
            assert_eq!(capability.billing, Some(lane));
            assert!(capability.authenticated);
        }
    }
}
