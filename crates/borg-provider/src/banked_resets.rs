//! Official banked rate-limit reset inspection and redemption for subscription
//! providers that offer redeemable reset credits or grants.
//!
//! - **OpenAI Codex / ChatGPT**:
//!   - Summary on `GET /backend-api/wham/usage` (`rate_limit_reset_credits.available_count`)
//!   - Details on `GET /backend-api/wham/rate-limit-reset-credits`
//!   - Redeem on `POST /backend-api/wham/rate-limit-reset-credits/consume`
//!     with an idempotent `redeem_request_id` (and optional `credit_id`).
//! - **Anthropic Claude**:
//!   - Banked grants (`cedar_ember`) and weekly 5-hour wall reset (`juniper_tide`)
//!     on `GET /api/oauth/usage?cedar_ember=1&at_wall=1&skip_spend=1`
//!   - Redeem on `POST /api/organizations/{org_uuid}/reset_rate_limits`
//!     with `{"program":"cedar_ember","grant_id":...,"request_id":...}` or
//!     `{"program":"juniper_tide"}`.
//! - **Google Gemini / Antigravity and other providers**:
//!   Google Antigravity refreshes quotas on schedule and via automatic global
//!   resets rather than user-redeemable banked resets.

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::subscriptions::{self, Lane};

/// Provider-specific banked reset program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BankedResetProgram {
    CodexRateLimitCredit,
    ClaudeCedarEmber,
    ClaudeJuniperTide,
}

/// One redeemable (or currently gated) banked reset credit/grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BankedReset {
    /// Opaque credit or grant identifier (or `"juniper_tide"` for Claude's
    /// weekly 5-hour session reset).
    pub id: String,
    pub program: BankedResetProgram,
    pub label: String,
    pub resets_left: u32,
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub clears: Vec<String>,
    pub usable_now: bool,
    pub reason: Option<String>,
}

/// Summary of banked resets currently held by one subscription account.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BankedResetSummary {
    pub available_count: u32,
    pub usable_count: u32,
    pub next_expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub resets: Vec<BankedReset>,
}

impl BankedResetSummary {
    pub fn is_empty(&self) -> bool {
        self.available_count == 0 && self.resets.is_empty()
    }
}

/// Outcome returned by the provider's reset redemption endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BankedResetOutcome {
    Reset,
    AlreadyRedeemed,
    NothingToReset,
    NoCredit,
    Cooldown,
    Ineligible,
    Unavailable,
}

impl BankedResetOutcome {
    pub fn succeeded(self) -> bool {
        matches!(self, Self::Reset | Self::AlreadyRedeemed)
    }
}

/// Structured result of attempting to redeem one banked reset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BankedResetRedeemResult {
    pub outcome: BankedResetOutcome,
    pub windows_reset: Option<u32>,
    pub resets_left: Option<u32>,
    pub message: String,
}

/// Whether `lane` has an official banked reset API in Borg.
pub fn supports_banked_resets(lane: Lane) -> bool {
    matches!(lane, Lane::Codex | Lane::Claude)
}

/// Honest explanation when a user asks to inspect or redeem banked resets on a
/// provider that does not expose redeemable banked reset credits.
pub fn unsupported_banked_resets_reason(lane: Lane) -> String {
    match lane {
        Lane::Gemini => {
            "Google Gemini / Antigravity does not offer redeemable banked resets; quotas refresh on Google's schedule or through automatic global resets."
                .to_string()
        }
        _ => format!(
            "{} does not offer redeemable banked resets.",
            lane.label()
        ),
    }
}

fn parse_timestamp(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(text) = value.as_str() {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
            return Some(dt.with_timezone(&Utc));
        }
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f") {
            return Some(naive.and_utc());
        }
        if let Ok(secs) = trimmed.parse::<i64>() {
            return DateTime::from_timestamp(secs, 0);
        }
    } else if let Some(secs) = value.as_i64() {
        return DateTime::from_timestamp(secs, 0);
    }
    None
}

fn count_from_value(value: &Value) -> u32 {
    value
        .as_u64()
        .or_else(|| value.as_i64().filter(|n| *n > 0).map(|n| n as u64))
        .unwrap_or(0)
        .min(u32::MAX as u64) as u32
}

/// Parse the lightweight `rate_limit_reset_credits` summary from Codex `/wham/usage`.
pub fn parse_codex_usage_reset_summary(response: &Value) -> Option<BankedResetSummary> {
    let summary = response
        .get("rate_limit_reset_credits")
        .filter(|v| v.is_object())?;
    let available_count = count_from_value(&summary["available_count"]);
    if available_count == 0 {
        return None;
    }
    let next_expires_at = summary.get("next_expires_at").and_then(parse_timestamp);
    Some(BankedResetSummary {
        available_count,
        usable_count: available_count,
        next_expires_at,
        resets: Vec::new(),
    })
}

/// Parse detailed reset credits from Codex `GET /wham/rate-limit-reset-credits`.
pub fn parse_codex_reset_credits_details(
    response: &Value,
    now: DateTime<Utc>,
) -> BankedResetSummary {
    let mut resets = Vec::new();
    for credit in response
        .get("credits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(id) = credit
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let status = credit
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !status.eq_ignore_ascii_case("available") {
            continue;
        }
        if credit.get("is_supported_by_plan").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let expires_at = credit.get("expires_at").and_then(parse_timestamp);
        if expires_at.is_some_and(|exp| exp <= now) {
            continue;
        }
        let label = credit
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Full reset (Weekly + 5-hour)")
            .to_string();
        resets.push(BankedReset {
            id: id.to_string(),
            program: BankedResetProgram::CodexRateLimitCredit,
            label,
            resets_left: 1,
            expires_at,
            clears: vec!["5-hour".to_string(), "Weekly".to_string()],
            usable_now: true,
            reason: None,
        });
    }
    // Redeem earliest-expiring reset first, matching Codex CLI.
    resets.sort_by(|left, right| match (left.expires_at, right.expires_at) {
        (Some(a), Some(b)) => a.cmp(&b).then_with(|| left.id.cmp(&right.id)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => left.id.cmp(&right.id),
    });
    let reported_count = count_from_value(&response["available_count"]);
    let detail_count = resets.len() as u32;
    let available_count = if detail_count > 0 {
        detail_count.max(reported_count)
    } else {
        reported_count
    };
    let next_expires_at = resets.iter().filter_map(|reset| reset.expires_at).min();
    BankedResetSummary {
        available_count,
        usable_count: if detail_count > 0 {
            detail_count
        } else {
            available_count
        },
        next_expires_at,
        resets,
    }
}

/// Parse the response from Codex `POST /wham/rate-limit-reset-credits/consume`.
pub fn parse_codex_consume_response(response: &Value) -> Result<BankedResetRedeemResult> {
    let code = response
        .get("code")
        .and_then(Value::as_str)
        .context("Codex reset response omitted result code")?;
    let windows_reset = response
        .get("windows_reset")
        .and_then(Value::as_u64)
        .map(|n| n.min(u32::MAX as u64) as u32);
    let (outcome, message) = match code {
        "reset" => (
            BankedResetOutcome::Reset,
            match windows_reset {
                Some(1) => "Codex usage limits reset (1 window cleared).".to_string(),
                Some(n) if n > 1 => {
                    format!("Codex usage limits reset ({n} windows cleared).")
                }
                _ => "Codex usage limits reset.".to_string(),
            },
        ),
        "already_redeemed" => (
            BankedResetOutcome::AlreadyRedeemed,
            "This Codex reset request was already redeemed.".to_string(),
        ),
        "nothing_to_reset" => (
            BankedResetOutcome::NothingToReset,
            "Codex reported nothing to reset (at least one covered window must have under 80% remaining)."
                .to_string(),
        ),
        "no_credit" => (
            BankedResetOutcome::NoCredit,
            "No available Codex banked reset credit remains on this account.".to_string(),
        ),
        other => (
            BankedResetOutcome::Unavailable,
            format!("Codex did not apply the reset ({other})."),
        ),
    };
    Ok(BankedResetRedeemResult {
        outcome,
        windows_reset,
        resets_left: None,
        message,
    })
}

fn claude_window_label(key: &str) -> String {
    match key {
        "five_hour" | "session" => "5-hour".to_string(),
        "seven_day" | "weekly_all" => "Weekly".to_string(),
        "seven_day_overage_included" => "Weekly (overage)".to_string(),
        "seven_day_opus" => "Weekly · Opus".to_string(),
        "seven_day_sonnet" => "Weekly · Sonnet".to_string(),
        other => other.replace('_', " "),
    }
}

/// Parse Claude banked resets (`cedar_ember`) and weekly 5-hour wall reset
/// (`juniper_tide`) from `/api/oauth/usage?cedar_ember=1&at_wall=1&skip_spend=1`.
pub fn parse_claude_usage_resets(
    raw_limits: &Value,
    now: DateTime<Utc>,
) -> Option<BankedResetSummary> {
    let mut resets = Vec::new();

    // Free recurring weekly 5-hour wall reset (`juniper_tide`), offered first
    // when available so users do not burn a banked full reset unnecessarily.
    if let Some(juniper) = raw_limits.get("juniper_tide").filter(|v| v.is_object()) {
        let eligible = juniper
            .get("eligible")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let arm_reset = juniper.get("arm").and_then(Value::as_str) == Some("reset");
        let available = juniper
            .get("available")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if eligible && arm_reset && available {
            resets.push(BankedReset {
                id: "juniper_tide".to_string(),
                program: BankedResetProgram::ClaudeJuniperTide,
                label: "Weekly 5-hour session reset".to_string(),
                resets_left: 1,
                expires_at: juniper.get("weekly_resets_at").and_then(parse_timestamp),
                clears: vec!["5-hour".to_string()],
                usable_now: true,
                reason: None,
            });
        }
    }

    // Banked promotional / launch grants (`cedar_ember`).
    if let Some(cedar) = raw_limits.get("cedar_ember").filter(|v| v.is_object()) {
        let next_grant_id = cedar
            .get("next_grant_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let cooldown_until = cedar.get("cooldown_until").and_then(parse_timestamp);
        let in_cooldown = cooldown_until.is_some_and(|at| at > now);

        for grant in cedar
            .get("grants")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(id) = grant
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let resets_left = count_from_value(&grant["resets_left"]);
            if resets_left == 0 {
                continue;
            }
            let expires_at = grant.get("ends_at").and_then(parse_timestamp);
            if expires_at.is_some_and(|exp| exp <= now) {
                continue;
            }
            let paused = grant
                .get("paused")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let use_requires_limit = grant
                .get("use_requires_limit")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let server_usable = grant
                .get("usable_now")
                .and_then(Value::as_bool)
                .unwrap_or(!paused);
            let is_next = next_grant_id.is_none_or(|next| next == id);
            let clears: Vec<String> = grant
                .get("clears")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(claude_window_label)
                .collect();
            let label = grant
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if clears.is_empty() {
                        "Banked reset".to_string()
                    } else {
                        format!("Banked reset ({})", clears.join(" + "))
                    }
                });
            let (usable_now, reason) = if paused {
                (false, Some("paused by provider".to_string()))
            } else if in_cooldown {
                (false, Some("cooldown active".to_string()))
            } else if !is_next {
                (false, Some("queued behind next grant".to_string()))
            } else if !server_usable {
                (
                    false,
                    Some(if use_requires_limit {
                        "usable once a covered limit is reached".to_string()
                    } else {
                        "not currently usable".to_string()
                    }),
                )
            } else {
                (true, None)
            };
            resets.push(BankedReset {
                id: id.to_string(),
                program: BankedResetProgram::ClaudeCedarEmber,
                label,
                resets_left,
                expires_at,
                clears,
                usable_now,
                reason,
            });
        }
    }

    if resets.is_empty() {
        return None;
    }

    let available_count: u32 = resets.iter().map(|r| r.resets_left).sum();
    let usable_count: u32 = resets
        .iter()
        .filter(|r| r.usable_now)
        .map(|r| r.resets_left)
        .sum();
    let next_expires_at = resets.iter().filter_map(|r| r.expires_at).min();
    Some(BankedResetSummary {
        available_count,
        usable_count,
        next_expires_at,
        resets,
    })
}

/// Parse the response from Claude `POST /api/organizations/{org}/reset_rate_limits`.
pub fn parse_claude_redeem_response(response: &Value) -> Result<BankedResetRedeemResult> {
    let result = response
        .get("result")
        .or_else(|| response.get("code"))
        .and_then(Value::as_str)
        .context("Claude reset response omitted result")?;
    let resets_left = response
        .get("resets_left")
        .and_then(Value::as_u64)
        .map(|n| n.min(u32::MAX as u64) as u32);
    let (outcome, message) = match result {
        "reset" => (
            BankedResetOutcome::Reset,
            match resets_left {
                Some(0) => "Claude usage limits reset (0 resets left in grant).".to_string(),
                Some(1) => "Claude usage limits reset (1 reset left in grant).".to_string(),
                Some(n) => format!("Claude usage limits reset ({n} resets left in grant)."),
                None => "Claude usage limits reset.".to_string(),
            },
        ),
        "already_used" => (
            BankedResetOutcome::AlreadyRedeemed,
            "This Claude reset was already redeemed.".to_string(),
        ),
        "not_limited" => (
            BankedResetOutcome::NothingToReset,
            "Claude reported no active usage limit to reset right now.".to_string(),
        ),
        "cooldown" => (
            BankedResetOutcome::Cooldown,
            "Claude reset is currently on cooldown; wait before redeeming again.".to_string(),
        ),
        "ineligible" => (
            BankedResetOutcome::Ineligible,
            "This Claude account is not eligible for that reset.".to_string(),
        ),
        "unavailable" => (
            BankedResetOutcome::Unavailable,
            "This Claude reset is currently unavailable.".to_string(),
        ),
        other => (
            BankedResetOutcome::Unavailable,
            format!("Claude did not apply the reset ({other})."),
        ),
    };
    Ok(BankedResetRedeemResult {
        outcome,
        windows_reset: None,
        resets_left,
        message,
    })
}

async fn resolve_subscription_account(
    lane: Lane,
    account: Option<&str>,
) -> Result<subscriptions::Account> {
    let accounts = subscriptions::accounts(lane).await?;
    ensure!(
        !accounts.is_empty(),
        "no {} subscription login is connected; {}",
        lane.label(),
        lane.connect_hint()
    );
    match account {
        Some(name) => accounts
            .into_iter()
            .find(|candidate| candidate.name == name)
            .with_context(|| {
                format!(
                    "{} subscription account `{name}` was not found",
                    lane.label()
                )
            }),
        None => accounts
            .iter()
            .find(|candidate| candidate.active)
            .cloned()
            .or_else(|| accounts.into_iter().next())
            .with_context(|| format!("no active {} subscription account", lane.label())),
    }
}

/// Fetch fresh banked resets for a provider lane and optional account name.
pub async fn inspect_lane_resets(
    lane: Lane,
    account: Option<&str>,
) -> Result<(String, BankedResetSummary)> {
    if !supports_banked_resets(lane) {
        bail!("{}", unsupported_banked_resets_reason(lane));
    }
    let selected = resolve_subscription_account(lane, account).await?;
    let summary = match lane {
        Lane::Codex => {
            let limits = crate::provider::read_codex_account_rate_limits(selected.path).await?;
            limits.banked_resets.unwrap_or_default()
        }
        Lane::Claude => {
            let limits =
                crate::provider::read_claude_account_rate_limits(selected.path.as_deref(), true)
                    .await?;
            limits.banked_resets.unwrap_or_default()
        }
        _ => unreachable!("guarded by supports_banked_resets"),
    };
    Ok((selected.name, summary))
}

/// Select the target reset from `summary`: either an explicit id or the first
/// usable reset (earliest expiring for Codex; free weekly 5h reset first for
/// Claude, then the server's next usable grant).
pub fn select_reset_to_redeem(
    summary: &BankedResetSummary,
    reset_id: Option<&str>,
) -> Result<Option<BankedReset>> {
    if let Some(wanted) = reset_id {
        let found = summary
            .resets
            .iter()
            .find(|reset| reset.id == wanted)
            .cloned()
            .with_context(|| format!("banked reset `{wanted}` is not available on this account"))?;
        ensure!(
            found.usable_now,
            "banked reset `{}` cannot be redeemed right now: {}",
            found.label,
            found.reason.as_deref().unwrap_or("not currently eligible")
        );
        return Ok(Some(found));
    }
    if let Some(usable) = summary.resets.iter().find(|reset| reset.usable_now) {
        return Ok(Some(usable.clone()));
    }
    if let Some(blocked) = summary.resets.first() {
        bail!(
            "banked reset `{}` cannot be redeemed right now: {}",
            blocked.label,
            blocked
                .reason
                .as_deref()
                .unwrap_or("not currently eligible")
        );
    }
    if summary.available_count > 0 {
        return Ok(None);
    }
    bail!("no banked resets are available on this account")
}

/// Redeem one banked reset for `lane` (and optional named subscription account).
///
/// Always requires explicit human confirmation at the caller boundary — this
/// function performs the irreversible provider POST with an idempotent request
/// identifier.
pub async fn redeem_lane_reset(
    lane: Lane,
    account: Option<&str>,
    reset_id: Option<&str>,
) -> Result<(String, Option<BankedReset>, BankedResetRedeemResult)> {
    if !supports_banked_resets(lane) {
        bail!("{}", unsupported_banked_resets_reason(lane));
    }
    let selected = resolve_subscription_account(lane, account).await?;
    let (_, summary) = inspect_lane_resets(lane, Some(&selected.name)).await?;
    let chosen = select_reset_to_redeem(&summary, reset_id)?;
    let request_id = Uuid::new_v4().to_string();

    let result = match lane {
        Lane::Codex => {
            let credit_id = chosen.as_ref().map(|r| r.id.as_str());
            let raw = crate::openai_subscription::consume_rate_limit_reset_credit(
                selected.path.clone(),
                credit_id,
                &request_id,
            )
            .await?;
            parse_codex_consume_response(&raw)?
        }
        Lane::Claude => {
            #[cfg(not(feature = "claude"))]
            {
                let _ = request_id;
                bail!("Claude banked resets require the Claude subscription adapter");
            }
            #[cfg(feature = "claude")]
            {
                let reset = chosen
                    .as_ref()
                    .context("no redeemable Claude reset grant was reported")?;
                let authority =
                    crate::claude_subscription::AuthAuthority::resolve(selected.path.as_deref())?;
                let access = crate::claude_subscription::discover(authority).await?;
                let raw = match reset.program {
                    BankedResetProgram::ClaudeJuniperTide => {
                        crate::claude_subscription::reset_rate_limits(
                            &access,
                            &access.profile.identity,
                            "juniper_tide",
                            None,
                            None,
                        )
                        .await?
                    }
                    BankedResetProgram::ClaudeCedarEmber => {
                        crate::claude_subscription::reset_rate_limits(
                            &access,
                            &access.profile.identity,
                            "cedar_ember",
                            Some(&reset.id),
                            Some(&request_id),
                        )
                        .await?
                    }
                    BankedResetProgram::CodexRateLimitCredit => {
                        bail!("mismatched reset program for Claude");
                    }
                };
                let parsed = parse_claude_redeem_response(&raw)?;
                if parsed.outcome.succeeded() {
                    crate::provider::clear_claude_usage_cache(
                        &access.profile.identity.subscription_id(),
                    );
                }
                parsed
            }
        }
        _ => unreachable!("guarded by supports_banked_resets"),
    };
    Ok((selected.name, chosen, result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn codex_reset_credits_filter_non_available_and_sort_earliest_expiry_first() {
        let now = DateTime::parse_from_rfc3339("2026-11-29T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let payload = json!({
            "available_count": 2,
            "credits": [
                {
                    "id": "credit-later",
                    "reset_type": "codex_rate_limits",
                    "status": "available",
                    "granted_at": "2026-11-20T00:00:00Z",
                    "expires_at": "2026-12-20T00:00:00Z",
                    "title": "Later reset"
                },
                {
                    "id": "credit-expired",
                    "reset_type": "codex_rate_limits",
                    "status": "available",
                    "granted_at": "2026-10-01T00:00:00Z",
                    "expires_at": "2026-11-01T00:00:00Z",
                    "title": "Expired reset"
                },
                {
                    "id": "credit-redeemed",
                    "reset_type": "codex_rate_limits",
                    "status": "redeemed",
                    "granted_at": "2026-11-10T00:00:00Z",
                    "expires_at": "2026-12-10T00:00:00Z"
                },
                {
                    "id": "credit-soonest",
                    "reset_type": "codex_rate_limits",
                    "status": "available",
                    "granted_at": "2026-11-26T00:00:00Z",
                    "expires_at": "2026-12-05T00:00:00Z",
                    "title": "Full reset (Weekly + 5 hr)"
                }
            ]
        });
        let summary = parse_codex_reset_credits_details(&payload, now);
        assert_eq!(summary.available_count, 2);
        assert_eq!(summary.usable_count, 2);
        assert_eq!(summary.resets.len(), 2);
        assert_eq!(summary.resets[0].id, "credit-soonest");
        assert_eq!(summary.resets[1].id, "credit-later");
        assert_eq!(summary.next_expires_at, summary.resets[0].expires_at);
    }

    #[test]
    fn codex_consume_codes_map_to_structured_outcomes() {
        let ok =
            parse_codex_consume_response(&json!({"code": "reset", "windows_reset": 2})).unwrap();
        assert_eq!(ok.outcome, BankedResetOutcome::Reset);
        assert_eq!(ok.windows_reset, Some(2));
        assert!(ok.outcome.succeeded());

        let nothing = parse_codex_consume_response(&json!({"code": "nothing_to_reset"})).unwrap();
        assert_eq!(nothing.outcome, BankedResetOutcome::NothingToReset);
        assert!(!nothing.outcome.succeeded());

        let already = parse_codex_consume_response(&json!({"code": "already_redeemed"})).unwrap();
        assert_eq!(already.outcome, BankedResetOutcome::AlreadyRedeemed);
        assert!(already.outcome.succeeded());
    }

    #[test]
    fn claude_parses_juniper_tide_and_cedar_ember_grants() {
        let now = DateTime::parse_from_rfc3339("2026-11-29T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let raw = json!({
            "juniper_tide": {
                "eligible": true,
                "arm": "reset",
                "available": true,
                "weekly_resets_at": "2026-12-03T12:00:00Z"
            },
            "cedar_ember": {
                "eligible": true,
                "next_grant_id": "grant-1",
                "cooldown_until": null,
                "grants": [
                    {
                        "id": "grant-1",
                        "label": "Full reset",
                        "resets_left": 1,
                        "ends_at": "2026-12-10T22:00:00Z",
                        "clears": ["five_hour", "seven_day"],
                        "paused": false,
                        "usable_now": true,
                        "use_requires_limit": false
                    },
                    {
                        "id": "grant-2",
                        "label": "Queued reset",
                        "resets_left": 2,
                        "ends_at": "2026-12-20T22:00:00Z",
                        "clears": ["seven_day"],
                        "paused": false,
                        "usable_now": true,
                        "use_requires_limit": false
                    }
                ]
            }
        });
        let summary = parse_claude_usage_resets(&raw, now).expect("summary");
        assert_eq!(summary.available_count, 4);
        assert_eq!(summary.usable_count, 2);
        assert_eq!(summary.resets.len(), 3);
        // Free weekly 5h reset comes first.
        assert_eq!(
            summary.resets[0].program,
            BankedResetProgram::ClaudeJuniperTide
        );
        assert!(summary.resets[0].usable_now);
        assert_eq!(summary.resets[1].id, "grant-1");
        assert!(summary.resets[1].usable_now);
        assert_eq!(summary.resets[1].clears, vec!["5-hour", "Weekly"]);
        // Second grant is queued behind next_grant_id.
        assert_eq!(summary.resets[2].id, "grant-2");
        assert!(!summary.resets[2].usable_now);
        assert_eq!(
            summary.resets[2].reason.as_deref(),
            Some("queued behind next grant")
        );
    }

    #[test]
    fn claude_redeem_codes_map_cleanly() {
        let ok =
            parse_claude_redeem_response(&json!({"result": "reset", "resets_left": 0})).unwrap();
        assert_eq!(ok.outcome, BankedResetOutcome::Reset);
        assert_eq!(ok.resets_left, Some(0));

        let not_limited = parse_claude_redeem_response(&json!({"result": "not_limited"})).unwrap();
        assert_eq!(not_limited.outcome, BankedResetOutcome::NothingToReset);

        let cooldown = parse_claude_redeem_response(&json!({"result": "cooldown"})).unwrap();
        assert_eq!(cooldown.outcome, BankedResetOutcome::Cooldown);
    }
}
