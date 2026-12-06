//! Model-only access adapter for the OpenCode Go subscription route.
//!
//! # Scope
//!
//! This module resolves *access* and nothing else: the endpoint, the
//! subscription credential, the wire model id, and the one routing header the
//! service requires. It never spawns the `opencode` binary, never reads its
//! session state, and owns no tool loop. Once [`gateway`] returns, the turn
//! belongs to Borg: `NativeHarness` drives it through
//! `OpenAiCompatibleProvider` exactly like Kimi, GLM, or OpenRouter, so tool
//! calls are executed by Borg's own capabilities and permissions.
//!
//! This is the [`crate::subscription`] pattern applied to a route that happens
//! to be reached through a vendor that also ships an agent CLI. The plan is a
//! gateway configuration; the CLI is not in the path.
//!
//! # What this module is deliberately *not*
//!
//! It is not a general "OpenCode" adapter. OpenCode multiplexes many upstream
//! providers, and a user's `auth.json` may authenticate several of them
//! independently. Only the `opencode-go` route is known to expose an
//! authenticated OpenAI-compatible HTTP API that Borg can call directly; the
//! other routes have their own credentials and billing and generally no
//! Borg-reachable endpoint. [`gateway`] therefore *refuses* any model that is
//! not `opencode-go/…` instead of assuming that one authenticated route
//! implies the rest. See [`UNSUPPORTED_ROUTE_HINT`].
//!
//! # Credentials and billing
//!
//! The Go route bills against the user's Go allowance and is keyed by the
//! `opencode-go` subscription key alone, read through
//! [`crate::credentials::opencode_go_api_key`] from the key the user has
//! already configured. This module performs no login, no refresh, and no
//! credential writes. It never falls back to another vendor's key: doing so
//! would silently move spend onto a different account.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::ModelGateway;

/// Borg's catalog alias prefix for the Go route. `runtime.rs` applies this
/// prefix when it publishes the catalog, so a selected model reaches the
/// provider already namespaced and must be stripped before it goes on the wire.
pub const MODEL_PREFIX: &str = "opencode-go/";

/// OpenAI-compatible base for the Go route. This is the subscription host, not
/// a pay-as-you-go one; it is the same origin the catalog refresh already uses.
pub const BASE_URL: &str = "https://opencode.ai/zen/go/v1";

/// Required routing header. The service rejects a request without it with a
/// `MissingSessionID` error, so this is part of the wire contract rather than
/// an optimization.
pub const SESSION_HEADER: &str = "x-opencode-session";

/// Provider identity used in traces and diagnostics.
pub const LABEL: &str = "opencode-go";

/// Shown when a non-Go OpenCode model reaches this adapter.
pub const UNSUPPORTED_ROUTE_HINT: &str = "only the `opencode-go` route exposes an API Borg can call directly; other OpenCode routes \
     keep their own credentials and billing and still run through the OpenCode agent";

/// The chat-completions endpoint for the Go route.
pub fn chat_completions_endpoint() -> String {
    format!("{BASE_URL}/chat/completions")
}

/// Whether `model` names the Go route.
pub fn is_go_model(model: &str) -> bool {
    wire_model(model).is_some()
}

/// Whether `model` names a free Go-route model.
///
/// Free models do not consume the Go subscription allowance, so an exhausted
/// allowance must not prevent Borg from admitting a worker that selects one.
pub fn is_free_go_model(model: &str) -> bool {
    wire_model(model).is_some_and(|id| id.ends_with("-free"))
}

/// The upstream model id for a Borg `opencode-go/<model>` alias.
///
/// Returns `None` for every other model, including bare ids and other OpenCode
/// routes, so a caller cannot accidentally spend Go allowance on a model the
/// user selected from a different provider.
pub fn wire_model(model: &str) -> Option<&str> {
    let upstream = model.trim().strip_prefix(MODEL_PREFIX)?.trim();
    (!upstream.is_empty()).then_some(upstream)
}

/// The value sent as [`SESSION_HEADER`].
///
/// The service uses this only to route a conversation's turns consistently, so
/// it is derived from the Borg session id and stays stable for the life of that
/// session. The plain hyphenated UUID form is what the route accepts; it
/// carries no credential material.
pub fn session_header_value(session_id: Uuid) -> String {
    session_id.to_string()
}

/// Build the access gateway for a Go-route model, resolving the configured
/// subscription key.
///
/// Fails, rather than falling back, when the route is wrong or the
/// subscription is not connected.
pub fn gateway(model: &str, session_id: Uuid) -> Result<ModelGateway> {
    let Some(api_key) = crate::credentials::opencode_go_api_key() else {
        bail!(
            "OpenCode Go is not connected; run `borg login opencode --api-key` or set \
             OPENCODE_GO_API_KEY to use {model}"
        );
    };
    gateway_with_key(model, session_id, &api_key)
}

/// [`gateway`] with the credential supplied by the caller.
///
/// Kept separate so the wire contract can be exercised without reading, or
/// depending on the presence of, a real subscription key.
pub fn gateway_with_key(model: &str, session_id: Uuid, api_key: &str) -> Result<ModelGateway> {
    let Some(upstream_model) = wire_model(model) else {
        bail!("`{model}` is not an OpenCode Go model: {UNSUPPORTED_ROUTE_HINT}");
    };
    let api_key = api_key.trim();
    if api_key.is_empty() {
        bail!("the OpenCode Go subscription key is empty; reconnect the subscription");
    }

    let mut headers = BTreeMap::new();
    headers.insert(SESSION_HEADER.to_string(), session_header_value(session_id));

    let mut gateway = ModelGateway::new(chat_completions_endpoint(), api_key);
    gateway.model = Some(upstream_model.to_string());
    gateway.label = Some(LABEL.to_string());
    gateway.headers = headers;
    Ok(gateway)
}

/// The catalog price for `model`, preferring the named provider.
///
/// Read-only and never fetched here: the document is loaded by the first native
/// turn that resolves a context window, so a process that has not made one
/// reports no price rather than guessing. A model the catalog omits has no
/// price, which keeps a cost estimate unavailable instead of invented.
/// Price of one model in the shared models.dev catalog, in micro-USD per
/// million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogPricing {
    pub input_microusd_per_million: u64,
    pub cached_input_microusd_per_million: u64,
    pub output_microusd_per_million: u64,
}

pub fn catalog_pricing(provider: Option<&str>, model: &str) -> Option<CatalogPricing> {
    let price = crate::models_catalog::pricing(provider.unwrap_or(MODELS_DEV_PROVIDER), model)?;
    Some(CatalogPricing {
        input_microusd_per_million: price.input,
        cached_input_microusd_per_million: price.cached_input,
        output_microusd_per_million: price.output,
    })
}

/// The context window for a Go-route `model`.
///
/// Neither the chat-completions response nor the Go `/models` list carries a
/// window, so without this `UsageUpdated` reports null: the context meter stays
/// blank and auto-compaction never engages. models.dev is the catalog OpenCode
/// itself resolves limits from, so it is consulted once per process and cached.
/// An unknown model stays `None` rather than guessing a window.
pub async fn context_window_tokens(model: &str) -> Option<u64> {
    let id = wire_model(model).unwrap_or_else(|| model.trim());
    if id.is_empty() {
        return None;
    }
    // One catalog for the whole process: this used to be the fetch that owned
    // the document, and pricing read from its copy of the parse.
    crate::models_catalog::ensure_loaded().await;
    crate::models_catalog::context_window(MODELS_DEV_PROVIDER, id)
}

const MODELS_DEV_PROVIDER: &str = "opencode-go";

/// Whether the Go route's model accepts image input, as the route's own model
/// catalog declares it.
///
/// The gateway answers an image sent to a text-only model with a 400 that
/// blames the model, so the catalog is read before the request is built: the
/// turn keeps its text, the images are withheld with a note the model can
/// read, and the failure becomes a message instead of a dead turn. `None`
/// means the catalog has not described the model — unknown stays unknown and
/// the request is sent as built. The cached catalog answers first; when it
/// does not describe the model at all it is refreshed once, because a client
/// that started offline keeps an empty cache until something asks.
pub async fn model_accepts_images(model: &str) -> Option<bool> {
    let wire = wire_model(model).unwrap_or_else(|| model.trim());
    if wire.is_empty() {
        return None;
    }
    let described = |entries: &[crate::runtime::DynamicModelEntry]| {
        entries
            .iter()
            .find(|entry| wire_model(&entry.id) == Some(wire))
            .and_then(|entry| entry.supports_images)
    };
    if let Some(accepts) = described(&crate::runtime::opencode_go_model_entries()) {
        return Some(accepts);
    }
    crate::runtime::refresh_opencode_go_model_catalog()
        .await
        .ok()?;
    described(&crate::runtime::opencode_go_model_entries())
}

/// If the Go model catalog declares `recommended_api == "responses"` for
/// `model`, return the native Responses API endpoint URL so Borg speaks
/// Responses directly instead of forcing the model through chat-completions
/// translation.
pub async fn responses_endpoint(model: &str) -> Option<String> {
    let wire = wire_model(model).unwrap_or_else(|| model.trim());
    if wire.is_empty() {
        return None;
    }
    let resolve = |route: crate::runtime::OpenCodeGoWireRoute| {
        (route.recommended_api == "responses").then(|| {
            let base = route
                .base_url
                .as_deref()
                .unwrap_or(BASE_URL)
                .trim_end_matches('/');
            format!("{base}/responses")
        })
    };
    if let Some(route) = crate::runtime::opencode_go_wire_route(wire) {
        return resolve(route);
    }
    crate::runtime::refresh_opencode_go_model_catalog()
        .await
        .ok()?;
    crate::runtime::opencode_go_wire_route(wire).and_then(resolve)
}

/// The catalog quotes dollars per million tokens; Borg accounts in micro-USD.
/// One allowance window the Go plan reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageWindow {
    /// The plan's own name for the window, titled for display.
    pub label: &'static str,
    /// Percentage of the window already spent, as the plan reports it.
    pub used_percent: u8,
    /// When the window refills.
    pub resets_at: Option<DateTime<Utc>>,
    /// The plan is serving nothing on this window.
    pub exhausted: bool,
}

/// The Go plan's own allowance report: `rolling`, `weekly` and `monthly`,
/// each with the percentage already spent and the moment it resets.
///
/// This is the only quota a key-billed coding plan exposes to a client, so
/// `/usage` reads it rather than estimating from token counts it would have to
/// guess a ceiling for.
pub async fn usage(key: &str) -> Result<Vec<UsageWindow>> {
    let key = key.trim();
    ensure!(!key.is_empty(), "the subscription key is empty");
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    let client = match CLIENT.get() {
        Some(client) => client.clone(),
        None => {
            let built = reqwest::Client::builder()
                .tcp_nodelay(true)
                .pool_idle_timeout(std::time::Duration::from_secs(90))
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .context("create OpenCode Go usage client")?;
            let _ = CLIENT.set(built);
            CLIENT
                .get()
                .cloned()
                .context("OpenCode Go usage client unavailable")?
        }
    };
    let response = client
        .get(format!("{BASE_URL}/usage"))
        .bearer_auth(key)
        .header("accept", "application/json")
        .send()
        .await
        .context("OpenCode Go usage connection failed")?;
    let status = response.status();
    ensure!(
        status.is_success(),
        "OpenCode Go usage unavailable (HTTP {status})"
    );
    let body: serde_json::Value = serde_json::from_str(
        &crate::provider::read_provider_success_response_text(response).await?,
    )
    .context("invalid OpenCode Go usage response")?;
    usage_from(&body)
}

/// Only the three windows the plan documents are read. A window that a future
/// plan adds is ignored rather than shown under a guessed label.
fn usage_from(body: &serde_json::Value) -> Result<Vec<UsageWindow>> {
    let usage = body
        .get("usage")
        .context("OpenCode Go usage response has no `usage`")?;
    usage
        .as_object()
        .context("OpenCode Go usage `usage` is not an object")?;
    let mut windows = Vec::new();
    for (key, label) in [
        ("rolling", "Rolling"),
        ("weekly", "Weekly"),
        ("monthly", "Monthly"),
    ] {
        let Some(window) = usage.get(key) else {
            continue;
        };
        let percent = window
            .get("percent")
            .and_then(serde_json::Value::as_f64)
            .with_context(|| format!("OpenCode Go `{key}` usage has no `percent`"))?;
        let status = window
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("ok");
        windows.push(UsageWindow {
            label,
            used_percent: percent.clamp(0.0, 100.0).round() as u8,
            resets_at: window
                .get("resetsAt")
                .and_then(serde_json::Value::as_str)
                .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
                .map(|at| at.with_timezone(&Utc)),
            exhausted: status != "ok",
        });
    }
    ensure!(!windows.is_empty(), "OpenCode Go reported no usage windows");
    Ok(windows)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_KEY: &str = "test-opencode-go-key";

    #[tokio::test]
    async fn go_catalog_answers_image_support_for_wire_and_prefixed_ids() {
        let entry = crate::runtime::DynamicModelEntry {
            id: "opencode-go/glm-5.3".to_string(),
            label: "GLM-5.3".to_string(),
            detail: None,
            supported_efforts: None,
            reasoning_mandatory: false,
            default_effort: None,
            supports_images: Some(false),
        };
        crate::runtime::set_opencode_go_model_entries(vec![entry]);
        // The request path knows the wire id; the picker knows the prefixed
        // alias. Both must resolve to the same catalog answer.
        assert_eq!(model_accepts_images("glm-5.3").await, Some(false));
        assert_eq!(
            model_accepts_images("opencode-go/glm-5.3").await,
            Some(false)
        );
        assert_eq!(model_accepts_images("  ").await, None);
    }

    /// The catalog publishes `opencode-go/<id>` but the service expects the
    /// bare id. Sending the alias through unchanged is a silent 4xx, so the
    /// mapping is part of the wire contract.
    #[test]
    fn go_aliases_map_to_their_upstream_model_id() {
        assert_eq!(
            wire_model("opencode-go/kimi-k2.7-code"),
            Some("kimi-k2.7-code")
        );
        assert_eq!(wire_model("  opencode-go/glm-5.3  "), Some("glm-5.3"));
        assert!(is_go_model("opencode-go/gpt-5.6-luna"));
        assert!(is_free_go_model("opencode-go/hungerg-free"));
        assert!(is_free_go_model("  opencode-go/beam-free  "));
        assert!(!is_free_go_model("opencode-go/deepseek-v4.1-flash"));
        assert!(!is_free_go_model("hungerg-free"));
    }

    /// The adapter must not treat "authenticated for one OpenCode route" as
    /// "authenticated for all of them". Each of these would otherwise be billed
    /// against the Go allowance, or fail upstream with the wrong credential.
    /// The plan reports percentages already spent, one per window, with its own
    /// reset time. This is the document `/usage` renders, so the shape is pinned
    /// against the service's real answer rather than a simplification of it.
    #[test]
    fn usage_windows_are_read_from_the_plans_own_report() {
        let body = serde_json::json!({
            "usage": {
                "rolling": {"status": "ok", "percent": 38, "resetsAt": "2026-11-08T01:28:44.000Z"},
                "weekly": {"status": "ok", "percent": 25.4, "resetsAt": "2026-11-09T00:00:00.000Z"},
                "monthly": {"status": "blocked", "percent": 100, "resetsAt": "2026-12-07T15:25:03.000Z"}
            }
        });
        let windows = usage_from(&body).unwrap();
        let labels: Vec<&str> = windows.iter().map(|window| window.label).collect();
        assert_eq!(labels, ["Rolling", "Weekly", "Monthly"]);
        assert_eq!(windows[0].used_percent, 38);
        assert_eq!(windows[1].used_percent, 25);
        assert!(!windows[0].exhausted);
        assert!(windows[2].exhausted, "a non-ok status serves nothing");
        assert_eq!(
            windows[0].resets_at.unwrap().to_rfc3339(),
            "2026-11-08T01:28:44+00:00"
        );
    }

    /// A window the plan stops reporting is skipped, and a report with no
    /// windows at all is an error rather than an empty capability that would
    /// read as "no quota".
    #[test]
    fn an_unreadable_usage_report_is_an_error() {
        assert!(usage_from(&serde_json::json!({"usage": {}})).is_err());
        assert!(usage_from(&serde_json::json!({})).is_err());
        assert!(
            usage_from(&serde_json::json!({"usage": {"weekly": {"status": "ok"}}})).is_err(),
            "a window without a percentage cannot be rendered"
        );
    }

    #[test]
    fn non_go_routes_are_refused_rather_than_assumed() {
        for model in [
            "opencode/kimi-k2.7-code",
            "kimi-k2.7-code",
            "opencode-go/",
            "opencode-go/   ",
            "",
            "openrouter/auto",
        ] {
            assert_eq!(wire_model(model), None, "{model}");
            assert!(!is_go_model(model), "{model}");
            assert!(
                gateway_with_key(model, Uuid::new_v4(), TEST_KEY).is_err(),
                "{model} must not produce a Go gateway"
            );
        }
    }

    /// The route rejects a request without `x-opencode-session`
    /// (`MissingSessionID`), so losing the header is a hard outage rather than
    /// a degradation. This pins the header name, the endpoint, and the stripped
    /// wire model together — the exact shape a model-only turn puts on the wire.
    #[test]
    fn gateway_carries_the_required_session_routing_header() {
        let session_id = Uuid::new_v4();
        let gateway = gateway_with_key("opencode-go/kimi-k2.7-code", session_id, TEST_KEY).unwrap();

        assert_eq!(
            gateway.endpoint,
            "https://opencode.ai/zen/go/v1/chat/completions"
        );
        assert_eq!(gateway.model.as_deref(), Some("kimi-k2.7-code"));
        assert_eq!(gateway.label.as_deref(), Some(LABEL));
        assert_eq!(
            gateway.headers.get(SESSION_HEADER).map(String::as_str),
            Some(session_id.to_string().as_str())
        );
        // Access only: the adapter contributes no request-body fields, so it
        // cannot alter the conversation, tools, or streaming contract that the
        // shared provider owns.
        assert!(gateway.body.is_empty());
        assert!(gateway.variant_bodies.is_empty());
    }

    /// A session's turns must route consistently, and two sessions must not
    /// collide.
    #[test]
    fn session_header_is_stable_per_session_and_distinct_across_sessions() {
        let session_id = Uuid::new_v4();
        let first = gateway_with_key("opencode-go/glm-5.3", session_id, TEST_KEY).unwrap();
        let second = gateway_with_key("opencode-go/glm-5.3", session_id, TEST_KEY).unwrap();
        assert_eq!(first.headers, second.headers);

        let other = gateway_with_key("opencode-go/glm-5.3", Uuid::new_v4(), TEST_KEY).unwrap();
        assert_ne!(first.headers, other.headers);
    }

    /// The subscription key reaches the transport but must never reach a log,
    /// a trace, or an error message.
    #[test]
    fn the_subscription_key_is_never_rendered() {
        let gateway = gateway_with_key("opencode-go/kimi-k3", Uuid::new_v4(), TEST_KEY).unwrap();
        assert_eq!(gateway.bearer_token, TEST_KEY);

        let rendered = format!("{gateway:?}");
        assert!(!rendered.contains(TEST_KEY), "{rendered}");
        assert!(rendered.contains("[redacted]"), "{rendered}");
        // Header *names* are diagnostic; values are not.
        assert!(rendered.contains(SESSION_HEADER), "{rendered}");
    }

    #[test]
    fn a_blank_subscription_key_is_refused() {
        for key in ["", "   "] {
            let error = gateway_with_key("opencode-go/kimi-k3", Uuid::new_v4(), key)
                .expect_err("blank key must not build a gateway");
            assert!(error.to_string().contains("empty"), "{error}");
        }
    }

    /// Prices come from the same document, per provider and model. A model with
    /// no cached-input rate is excluded: the estimates that read this need that
    /// rate, and half a price would become a wrong decision about spending.
    #[test]
    fn prices_are_read_from_the_models_dev_catalog() {
        let payload = serde_json::json!({
            "anthropic": {
                "models": {
                    "claude-opus-5": {
                        "cost": {"input": 5, "output": 25, "cache_read": 0.5, "cache_write": 6.25}
                    },
                    "no-cache-rate": {"cost": {"input": 1, "output": 2}}
                }
            },
            "opencode-go": {
                "models": {
                    "qwen3.7-max": {
                        "cost": {"input": 2.5, "output": 7.5, "cache_read": 0.5}
                    }
                }
            }
        });
        let _catalog = crate::models_catalog::set_for_test(crate::models_catalog::parse(&payload));
        let anthropic =
            crate::models_catalog::pricing("anthropic", "claude-opus-5").expect("anthropic price");
        assert_eq!(anthropic.input, 5_000_000);
        assert_eq!(anthropic.cached_input, 500_000);
        assert_eq!(anthropic.output, 25_000_000);
        let go = crate::models_catalog::pricing("opencode-go", "qwen3.7-max").expect("go price");
        assert_eq!(go.cached_input, 500_000);
        // A model with no cached-input rate has no price at all rather than a
        // half one that would misstate what a cache hit saves.
        assert_eq!(
            crate::models_catalog::pricing("anthropic", "no-cache-rate"),
            None
        );
        assert!(catalog_pricing(Some("anthropic"), "claude-opus-5").is_some());
    }

    /// models.dev carries the window under the Go provider's `limit.context`.
    /// Losing that field would silently blank the context meter and disable
    /// auto-compaction rather than fail loudly.
    #[test]
    fn context_windows_are_read_from_the_models_dev_catalog() {
        let payload = serde_json::json!({
            "opencode-go": {
                "models": {
                    "kimi-k2.7-code": {"limit": {"context": 262_144, "output": 262_144}},
                    "glm-5.3": {"limit": {"context": 1_000_000}},
                    "no-window": {"limit": {"output": 100}},
                    "zero": {"limit": {"context": 0}},
                }
            },
            "openrouter": {
                "models": {"deepseek/deepseek-v4.1-flash": {"limit": {"context": 1_048_576}}}
            }
        });
        let _catalog = crate::models_catalog::set_for_test(crate::models_catalog::parse(&payload));
        assert_eq!(
            crate::models_catalog::context_window("opencode-go", "kimi-k2.7-code"),
            Some(262_144)
        );
        assert_eq!(
            crate::models_catalog::context_window("opencode-go", "glm-5.3"),
            Some(1_000_000)
        );
        assert_eq!(
            crate::models_catalog::context_window("opencode-go", "no-window"),
            None
        );
        assert_eq!(
            crate::models_catalog::context_window("opencode-go", "zero"),
            None
        );
        // Another provider's models must not leak into the Go route.
        assert_eq!(
            crate::models_catalog::context_window("opencode-go", "deepseek/deepseek-v4.1-flash"),
            None
        );
    }
}
