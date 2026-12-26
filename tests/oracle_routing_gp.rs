// SPDX-License-Identifier: AGPL-3.0-or-later
//! Executable behavioral oracle for `docs/behavioral-oracle.md` Domains 1-3.
//!
//! Every test names the exact `ORACLE-*` contract it pins and pairs a
//! positive assertion with a negative control that distinguishes the
//! behavior from a nearby wrong implementation:
//!
//! * Domain 1 (`ORACLE-ROUTE-01..05`): terminal HTTP status and exhaustion.
//! * Domain 2 (`ORACLE-ORDER-01..05`): pinned prefixes and learned
//!   reranking (EWMA, GP surrogate, dynamic order, stickiness).
//! * Domain 3 (`ORACLE-RL-01..04`): rate-limit backoff and `Retry-After`
//!   bounds.
//!
//! Every upstream is a local mock; no test performs a live network call.

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use ccr_rust::config::Config;
#[cfg(feature = "gp")]
use ccr_rust::config::{GpAcquisitionStrategy, GpRoutingRuntimeConfig};
#[cfg(feature = "gp")]
use ccr_rust::gp_router::{GpRequestFeaturesInput, GpRequestRouter};
use ccr_rust::ratelimit::RateLimitTracker;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use support::skip_if_localhost_bind_unavailable;
use tower::ServiceExt;

mod support;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn anthropic_body(model: &str) -> Value {
    json!({
        "model": model,
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 16
    })
}

/// Body whose `system` + first user message produce a sticky conversation key.
fn sticky_body() -> Value {
    json!({
        "model": "mocka,test-model",
        "system": "sticky-system",
        "messages": [{"role": "user", "content": "hello sticky"}],
        "max_tokens": 16
    })
}

/// The conversation key the router derives from [`sticky_body`].
fn sticky_key() -> String {
    let system = json!("sticky-system");
    let content = json!("hello sticky");
    ccr_rust::stickiness::StickySessionTracker::conversation_key_from_parts(
        Some(&system),
        Some(&ccr_rust::stickiness::ConversationMessageRef {
            role: "user",
            content: &content,
            tool_call_id: None,
        }),
    )
    .expect("system + first user message produce a conversation key")
}

fn app_with_state(config: Config) -> (Router, ccr_rust::router::AppState) {
    let state = ccr_rust::router::AppState::from_config(config).unwrap();
    let app = support::base_routes().with_state(state.clone());
    (app, state)
}

async fn send(app: &Router, body: &Value) -> (StatusCode, HeaderMap, Value) {
    support::send_json_with_headers(app, "/v1/messages", body).await
}

async fn send_with_headers(
    app: &Router,
    body: &Value,
    extra_headers: &[(&'static str, &'static str)],
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header(header::CONTENT_TYPE, "application/json");
    for (name, value) in extra_headers {
        builder = builder.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(
            builder
                .body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let parsed = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, headers, parsed)
}

/// Terminal `error.details[].route` values in cascade order.
fn details_routes(body: &Value) -> Vec<String> {
    body["error"]["details"]
        .as_array()
        .expect("terminal response carries a details array")
        .iter()
        .map(|detail| {
            detail["route"]
                .as_str()
                .expect("detail carries a route")
                .to_string()
        })
        .collect()
}

fn retry_after_seconds(headers: &HeaderMap) -> u64 {
    headers
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("missing or invalid retry-after header: {headers:?}"))
}

/// OpenAI-protocol upstream that answers every request with `status`, an
/// optional `Retry-After` header, and a hit counter.
async fn spawn_status_upstream(
    status: u16,
    retry_after: Option<&'static str>,
) -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let status = StatusCode::from_u16(status).expect("valid upstream status");
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits = counter.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let mut builder = Response::builder()
                    .status(status)
                    .header(header::CONTENT_TYPE, "application/json");
                if let Some(retry_after) = retry_after {
                    builder = builder.header(header::RETRY_AFTER, retry_after);
                }
                builder
                    .body(Body::from(
                        serde_json::to_vec(&json!({"error": {"message": "upstream said no"}}))
                            .unwrap(),
                    ))
                    .unwrap()
            }
        }),
    );
    let url = support::spawn_upstream(app).await;
    (url, hits)
}

/// Upstream serving two models on one provider: `rate_limited_model` always
/// answers 429, every other model answers a valid chat completion.
async fn spawn_model_aware_upstream(
    rate_limited_model: &'static str,
) -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let limited_hits = Arc::new(AtomicUsize::new(0));
    let ok_hits = Arc::new(AtomicUsize::new(0));
    let limited = limited_hits.clone();
    let ok = ok_hits.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move |body: String| {
            let limited = limited.clone();
            let ok = ok.clone();
            async move {
                let requested_model = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("model")
                            .and_then(|model| model.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                if requested_model == rate_limited_model {
                    limited.fetch_add(1, Ordering::SeqCst);
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(header::RETRY_AFTER, "2")],
                        axum::Json(json!({"error": {"message": "rate limited"}})),
                    )
                        .into_response();
                }
                ok.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({
                    "id": "resp_ok",
                    "object": "chat.completion",
                    "created": 1,
                    "model": requested_model,
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "ok"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                }))
                .into_response()
            }
        }),
    );
    let url = support::spawn_upstream(app).await;
    (url, limited_hits, ok_hits)
}

/// A fail-mode request plugin that always rejects, appending one line to
/// `$CCR_COUNT_FILE` per invocation and writing a marker to stderr.
fn write_reject_plugin(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let script = dir.join("reject-pii.sh");
    let count_file = dir.join("plugin-invocations");
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         cat >/dev/null\n\
         echo x >> \"$CCR_COUNT_FILE\"\n\
         echo 'REJECTED-PAYLOAD-MARKER plugin stderr detail' >&2\n\
         exit 1\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).unwrap();
    (script, count_file)
}

fn single_tier_config(url: &str) -> Value {
    json!({
        "Providers": [{
            "name": "mock",
            "api_base_url": url,
            "api_key": "test-key",
            "models": ["test-model"]
        }],
        "Router": {
            "default": "mock,test-model",
            "tiers": ["mock,test-model"],
            "strictTierOrder": true,
            "tierRetries": {"mock": {"max_retries": 0}},
            "retrySweeps": {"enabled": false}
        },
        "API_TIMEOUT_MS": 5000
    })
}

fn two_tier_config(first_url: &str, second_url: &str) -> Value {
    json!({
        "Providers": [
            {
                "name": "mocka",
                "api_base_url": first_url,
                "api_key": "test-key",
                "models": ["test-model"]
            },
            {
                "name": "mockb",
                "api_base_url": second_url,
                "api_key": "test-key",
                "models": ["test-model"]
            }
        ],
        "Router": {
            "default": "mocka,test-model",
            "tiers": ["mocka,test-model", "mockb,test-model"],
            "strictTierOrder": true,
            "tierRetries": {"mocka": {"max_retries": 0}, "mockb": {"max_retries": 0}},
            "retrySweeps": {"enabled": false}
        },
        "API_TIMEOUT_MS": 5000
    })
}

fn direct_pin_config(pinned_url: &str, default_url: &str, ignore_direct: bool) -> Value {
    json!({
        "Providers": [
            {
                "name": "mocka",
                "api_base_url": default_url,
                "api_key": "test-key",
                "models": ["test-model"]
            },
            {
                "name": "mockb",
                "api_base_url": pinned_url,
                "api_key": "test-key",
                "models": ["test-model"]
            }
        ],
        "Router": {
            "default": "mocka,test-model",
            "tiers": ["mocka,test-model", "mockb,test-model"],
            "strictTierOrder": true,
            "ignoreDirect": ignore_direct,
            "tierRetries": {"mocka": {"max_retries": 0}, "mockb": {"max_retries": 0}},
            "retrySweeps": {"enabled": false}
        },
        "API_TIMEOUT_MS": 5000
    })
}

fn ewma_order_config(slow_url: &str, fast_url: &str, strict_tier_order: bool) -> Value {
    json!({
        "Providers": [
            {
                "name": "slow",
                "api_base_url": slow_url,
                "api_key": "test-key",
                "models": ["test-model"]
            },
            {
                "name": "fast",
                "api_base_url": fast_url,
                "api_key": "test-key",
                "models": ["test-model"]
            }
        ],
        "Router": {
            "default": "slow,test-model",
            "tiers": ["slow,test-model", "fast,test-model"],
            "strictTierOrder": strict_tier_order,
            "tierRetries": {"slow": {"max_retries": 0}, "fast": {"max_retries": 0}},
            "retrySweeps": {"enabled": false}
        },
        "API_TIMEOUT_MS": 5000
    })
}

/// Three samples per tier satisfy the EWMA `min_samples` gate and make the
/// latency-weighted ordering effectively deterministic (3600s vs 1ms).
fn seed_ewma(tracker: &ccr_rust::routing::EwmaTracker) {
    for _ in 0..3 {
        tracker.record_success("slow", 3600.0);
        tracker.record_success("fast", 0.001);
    }
}

fn sticky_config(first_url: &str, second_url: &str, third_url: &str) -> Value {
    json!({
        "Providers": [
            {
                "name": "mocka",
                "api_base_url": first_url,
                "api_key": "test-key",
                "models": ["test-model"]
            },
            {
                "name": "mockb",
                "api_base_url": second_url,
                "api_key": "test-key",
                "models": ["test-model"]
            },
            {
                "name": "mockc",
                "api_base_url": third_url,
                "api_key": "test-key",
                "models": ["test-model"]
            }
        ],
        "Router": {
            "default": "mocka,test-model",
            "tiers": ["mocka,test-model", "mockb,test-model", "mockc,test-model"],
            "strictTierOrder": true,
            "stickySessions": {"enabled": true, "ttlMs": 3_600_000},
            "tierRetries": {
                "mocka": {"max_retries": 0},
                "mockb": {"max_retries": 0},
                "mockc": {"max_retries": 0}
            },
            "retrySweeps": {"enabled": false}
        },
        "API_TIMEOUT_MS": 5000
    })
}

#[cfg(feature = "gp")]
fn gp_config() -> Config {
    support::load_config(&json!({
        "Providers": [{
            "name": "mock",
            "api_base_url": "http://127.0.0.1:1",
            "api_key": "test-key",
            "models": ["m0"]
        }],
        "Router": {"default": "mock,m0", "tiers": ["mock,m0"]}
    }))
}

#[cfg(feature = "gp")]
fn gp_input() -> GpRequestFeaturesInput<'static> {
    GpRequestFeaturesInput {
        max_tokens: Some(64),
        system: None,
        message_count: 1,
        prompt_chars: 13,
        tool_count: 0,
        has_tool_role: false,
        stream: false,
    }
}

#[cfg(feature = "gp")]
fn gp_tiers(count: usize) -> Vec<String> {
    (0..count).map(|idx| format!("mock,m{idx}")).collect()
}

#[cfg(feature = "gp")]
fn gp_ordered(count: usize) -> Vec<(String, String)> {
    (0..count)
        .map(|idx| (format!("mock,m{idx}"), format!("m{idx}")))
        .collect()
}

/// Build a router whose surrogate is fitted on eight slow observations for
/// `bad_index` and eight fast observations for `good_index`. The fit happens
/// on the final observation, so the model has seen both routes before it is
/// asked to rank them.
#[cfg(feature = "gp")]
fn fitted_router(
    canonical_tiers: &[String],
    max_candidates: usize,
    bad_index: usize,
    good_index: usize,
) -> GpRequestRouter {
    let observations_per_tier = 8;
    let router = GpRequestRouter::new(
        GpRoutingRuntimeConfig {
            enabled: true,
            max_candidates,
            buffer_capacity: 128,
            min_observations: observations_per_tier * 2,
            refit_interval: 0,
            acquisition: GpAcquisitionStrategy::Greedy,
            ..GpRoutingRuntimeConfig::default()
        },
        canonical_tiers,
    );
    let config = gp_config();
    let ordered = gp_ordered(canonical_tiers.len());
    let plan = router.plan_rerank_features(&ordered, &gp_input(), &config, 0, 16, 0);
    for _ in 0..observations_per_tier {
        router.record_attempt(&plan, &format!("mock,m{bad_index}"), 0, Some(1000.0));
    }
    for _ in 0..observations_per_tier {
        router.record_attempt(&plan, &format!("mock,m{good_index}"), 0, Some(0.001));
    }
    router
}

// ---------------------------------------------------------------------------
// Domain 1: terminal HTTP status and exhaustion (ORACLE-ROUTE)
// ---------------------------------------------------------------------------

/// ORACLE-ROUTE-01 (positive + negative): a fail-mode plugin rejection is
/// exactly one terminal HTTP 500 `transform_rejected` naming the plugin and
/// the tier that ran it; the plugin is invoked once (no retry, no cascade),
/// its stderr never reaches the client body, and no upstream is contacted.
#[tokio::test]
async fn oracle_route_01_plugin_rejection_is_terminal_http_500() {
    if skip_if_localhost_bind_unavailable("oracle_route_01_plugin_rejection_is_terminal_http_500") {
        return;
    }
    let plugin_dir = tempfile::tempdir().unwrap();
    let (script, count_file) = write_reject_plugin(plugin_dir.path());
    let (url, hits) = support::spawn_fixed_upstream(200, json!({})).await;
    let config = json!({
        "Providers": [
            {
                "name": "mocka",
                "api_base_url": url,
                "api_key": "test-key",
                "models": ["test-model"],
                "transformer": {"use": ["reject-pii"]}
            },
            {
                "name": "mockb",
                "api_base_url": url,
                "api_key": "test-key",
                "models": ["test-model"],
                "transformer": {"use": ["reject-pii"]}
            }
        ],
        "Router": {
            "default": "mocka,test-model",
            "tiers": ["mocka,test-model", "mockb,test-model"],
            "strictTierOrder": true,
            "tierRetries": {"mocka": {"max_retries": 0}, "mockb": {"max_retries": 0}},
            "retrySweeps": {"enabled": false}
        },
        "Plugins": {
            "plugins": {
                "reject-pii": {
                    "command": script.to_str().unwrap(),
                    "env": {"CCR_COUNT_FILE": count_file.to_str().unwrap()},
                    "stages": "request",
                    "on_error": "fail"
                }
            }
        },
        "API_TIMEOUT_MS": 5000
    });
    let (app, _state) = app_with_state(support::load_config(&config));

    let (status, headers, body) = send(&app, &anthropic_body("test-model")).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "body: {body}");
    assert_eq!(body["error"]["type"], "api_error");
    assert_eq!(body["error"]["code"], "transform_rejected");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("reject-pii"),
        "message must name the plugin: {message}"
    );
    assert_eq!(headers["x-ccr-served-route"], "mocka,test-model");
    assert!(headers.contains_key("x-ccr-request-id"));
    // Negative control: the plugin's stderr (and the rejected payload it may
    // echo) never reaches the client, and the rejection is neither retried
    // nor cascaded to the second tier (one invocation, zero upstream hits).
    let serialized = serde_json::to_string(&body).unwrap();
    assert!(
        !serialized.contains("REJECTED-PAYLOAD-MARKER"),
        "client body leaked plugin stderr: {serialized}"
    );
    let invocations =
        std::fs::read_to_string(&count_file).expect("fail-mode plugin must have been invoked");
    assert_eq!(
        invocations.lines().count(),
        1,
        "plugin invocations: {invocations:?}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a request-fatal plugin rejection must not reach the upstream"
    );
}

/// ORACLE-ROUTE-02 (positive): every tier answering 429 synthesizes a 429
/// with `Retry-After >= 1`, populated provenance headers, a request id, and
/// per-route `details[].retry_after_ms` in cascade order.
#[tokio::test]
async fn oracle_route_02_all_tiers_upstream_429_synthesizes_429_with_headers_and_details() {
    if skip_if_localhost_bind_unavailable(
        "oracle_route_02_all_tiers_upstream_429_synthesizes_429_with_headers_and_details",
    ) {
        return;
    }
    let (url_a, hits_a) = spawn_status_upstream(429, Some("3")).await;
    let (url_b, hits_b) = spawn_status_upstream(429, Some("7")).await;
    let (app, _state) = app_with_state(support::load_config(&two_tier_config(&url_a, &url_b)));

    let (status, headers, body) = send(&app, &anthropic_body("test-model")).await;

    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(body["error"]["code"], "rate_limited");
    let retry_after = retry_after_seconds(&headers);
    assert!(
        retry_after >= 1,
        "Retry-After floor is 1s, got {retry_after}"
    );
    assert_eq!(
        retry_after, 7,
        "Retry-After must reflect the maximum upstream hint"
    );
    assert_eq!(
        headers["x-ccr-rate-limited-tiers"],
        "mocka,test-model,mockb,test-model"
    );
    assert_eq!(
        headers["x-ccr-exhausted-tiers"],
        "mocka,test-model,mockb,test-model"
    );
    assert_eq!(headers["x-ccr-tier"], "mockb");
    assert!(headers.contains_key("x-ccr-request-id"));
    let details = body["error"]["details"].as_array().expect("details array");
    assert_eq!(details.len(), 2);
    assert_eq!(
        details_routes(&body),
        vec!["mocka,test-model", "mockb,test-model"]
    );
    assert_eq!(details[0]["reason"], "rate_limited");
    assert_eq!(details[0]["retry_after_ms"], 3000);
    assert_eq!(details[1]["reason"], "rate_limited");
    assert_eq!(details[1]["retry_after_ms"], 7000);
    assert_eq!(hits_a.load(Ordering::SeqCst), 1);
    assert_eq!(hits_b.load(Ordering::SeqCst), 1);
}

/// ORACLE-ROUTE-02 (negative control): one 500 mixed with 429s keeps the 503
/// classification. A mixed failure must never synthesize a 429, but the
/// rate-limit breakdown survives in `details`.
#[tokio::test]
async fn oracle_route_02_negative_mixed_500_and_429_returns_503_never_429() {
    if skip_if_localhost_bind_unavailable(
        "oracle_route_02_negative_mixed_500_and_429_returns_503_never_429",
    ) {
        return;
    }
    let (url_limited, hits_limited) = spawn_status_upstream(429, Some("3")).await;
    let (url_error, hits_error) =
        support::spawn_fixed_upstream(500, json!({"error": {"message": "boom"}})).await;
    let (app, _state) = app_with_state(support::load_config(&two_tier_config(
        &url_limited,
        &url_error,
    )));

    let (status, headers, body) = send(&app, &anthropic_body("test-model")).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {body}");
    assert_eq!(body["error"]["code"], "service_unavailable");
    assert!(
        !headers.contains_key("retry-after"),
        "a mixed failure must not synthesize the 429 Retry-After: {headers:?}"
    );
    let details = body["error"]["details"].as_array().expect("details array");
    assert!(
        details
            .iter()
            .any(|detail| detail["route"] == "mocka,test-model"
                && detail["reason"] == "rate_limited"),
        "the 429 breakdown must survive on the 503: {details:?}"
    );
    assert_eq!(headers["x-ccr-served-route"], "mockb,test-model");
    assert_eq!(hits_limited.load(Ordering::SeqCst), 1);
    assert_eq!(hits_error.load(Ordering::SeqCst), 1);
}

/// ORACLE-ROUTE-02 (positive, empty reason-specific list): a pure admission
/// deferral omits the empty `x-ccr-rate-limited-tiers` header, keeps the
/// always-present union header, and carries the deferred details entry with
/// a null retry hint.
#[tokio::test]
async fn oracle_route_02_pure_admission_deferral_keeps_the_union_header() {
    if skip_if_localhost_bind_unavailable(
        "oracle_route_02_pure_admission_deferral_keeps_the_union_header",
    ) {
        return;
    }
    let (slow_url, started, release) = support::spawn_blocking_upstream().await;
    let config = json!({
        "Providers": [{
            "name": "mocka",
            "api_base_url": slow_url,
            "api_key": "test-key",
            "models": ["test-model"],
            "maxInflightTokens": 1000
        }],
        "Router": {
            "default": "mocka,test-model",
            "tiers": ["mocka,test-model"],
            "strictTierOrder": true,
            "tierRetries": {"mocka": {"max_retries": 0}},
            "retrySweeps": {"enabled": false}
        },
        "API_TIMEOUT_MS": 5000
    });
    let (app, _state) = app_with_state(support::load_config(&config));
    let mut large_body = anthropic_body("test-model");
    large_body["messages"][0]["content"] =
        json!("The quick brown fox jumps over the lazy dog. ".repeat(400));

    let first = tokio::spawn({
        let app = app.clone();
        async move { send(&app, &large_body).await }
    });
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("the first request should reach the blocking upstream");

    let (status, headers, body) = send(&app, &anthropic_body("test-model")).await;
    release.notify_one();
    let (first_status, _, _) = first.await.unwrap();

    assert_eq!(first_status, StatusCode::OK);
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(body["error"]["code"], "rate_limited");
    let details = body["error"]["details"].as_array().expect("details array");
    assert_eq!(details[0]["reason"], "admission_deferred");
    assert!(details[0]["retry_after_ms"].is_null());
    assert!(
        !headers.contains_key("x-ccr-rate-limited-tiers"),
        "an empty rate-limited list must not be published: {headers:?}"
    );
    assert_eq!(headers["x-ccr-deferred-tiers"], "mocka,test-model");
    assert_eq!(headers["x-ccr-exhausted-tiers"], "mocka,test-model");
    let retry_after = retry_after_seconds(&headers);
    assert!(
        retry_after >= 1,
        "Retry-After floor is 1s, got {retry_after}"
    );
    assert!(headers.contains_key("x-ccr-request-id"));
}

/// ORACLE-ROUTE-03 (positive): when every tier is still inside a live local
/// backoff, the terminal 429 is synthesized with zero upstream attempts and
/// a `Retry-After` that reflects the tracker's real remaining backoff rather
/// than a fixed floor.
#[tokio::test]
async fn oracle_route_03_pre_skipped_backoff_synthesizes_429_with_zero_upstream_hits() {
    if skip_if_localhost_bind_unavailable(
        "oracle_route_03_pre_skipped_backoff_synthesizes_429_with_zero_upstream_hits",
    ) {
        return;
    }
    let (url, hits) = support::spawn_fixed_upstream(200, json!({})).await;
    let tracker = Arc::new(RateLimitTracker::new());
    tracker.record_429("mock,test-model", Some(Duration::from_secs(5)));
    let state =
        ccr_rust::router::AppState::from_config(support::load_config(&single_tier_config(&url)))
            .unwrap()
            .with_ratelimit_tracker(tracker);
    let app = support::base_routes().with_state(state);

    let (status, headers, body) = send(&app, &anthropic_body("test-model")).await;

    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a backed-off tier must be skipped before dispatch"
    );
    let retry_after = retry_after_seconds(&headers);
    assert!(
        (1..=5).contains(&retry_after),
        "Retry-After must reflect the live backoff window, got {retry_after}"
    );
    let details = body["error"]["details"].as_array().expect("details array");
    assert_eq!(details[0]["route"], "mock,test-model");
    let retry_after_ms = details[0]["retry_after_ms"].as_u64().unwrap();
    assert!(
        (4000..=5000).contains(&retry_after_ms),
        "details retry hint must be the live backoff, got {retry_after_ms}"
    );
}

/// ORACLE-ROUTE-03 (negative control): a tier skipped for a non-rate-limit
/// reason (open endpoint-auth circuit) never sets `saw_rate_limit`, so it
/// cannot manufacture a 429; the cascade ends in 503 with no upstream hits.
#[tokio::test]
async fn oracle_route_03_negative_non_rate_limit_skip_cannot_manufacture_429() {
    if skip_if_localhost_bind_unavailable(
        "oracle_route_03_negative_non_rate_limit_skip_cannot_manufacture_429",
    ) {
        return;
    }
    let (url, hits) = support::spawn_fixed_upstream(200, json!({})).await;
    let breaker = Arc::new(ccr_rust::circuit_breaker::CircuitBreaker::new());
    breaker.record_failure(
        "mock,test-model",
        ccr_rust::circuit_breaker::CircuitFailureKind::EndpointAuthOrMissing,
    );
    let state =
        ccr_rust::router::AppState::from_config(support::load_config(&single_tier_config(&url)))
            .unwrap()
            .with_circuit_breaker(breaker);
    let app = support::base_routes().with_state(state);

    let (status, headers, body) = send(&app, &anthropic_body("test-model")).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {body}");
    assert_eq!(body["error"]["code"], "service_unavailable");
    assert!(
        !headers.contains_key("retry-after"),
        "a non-rate-limit skip must not synthesize a 429: {headers:?}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "the open circuit must be skipped without an upstream attempt"
    );
}

/// ORACLE-ROUTE-04 (positive): a deterministic 401 stops retries on its tier,
/// is classified `EndpointAuthOrMissing`, and is memoized so later sweeps
/// skip it entirely (exactly one upstream hit for the whole request).
#[tokio::test]
async fn oracle_route_04_deterministic_4xx_rejection_is_memoized_across_sweeps() {
    if skip_if_localhost_bind_unavailable(
        "oracle_route_04_deterministic_4xx_rejection_is_memoized_across_sweeps",
    ) {
        return;
    }
    let (url_auth, hits_auth) =
        support::spawn_fixed_upstream(401, json!({"error": {"message": "bad key"}})).await;
    let (url_limited, _hits_limited) = spawn_status_upstream(429, Some("1")).await;
    let config = json!({
        "Providers": [
            {
                "name": "mocka",
                "api_base_url": url_auth,
                "api_key": "test-key",
                "models": ["test-model"]
            },
            {
                "name": "mockb",
                "api_base_url": url_limited,
                "api_key": "test-key",
                "models": ["test-model"]
            }
        ],
        "Router": {
            "default": "mocka,test-model",
            "tiers": ["mocka,test-model", "mockb,test-model"],
            "strictTierOrder": true,
            "tierRetries": {"mocka": {"max_retries": 0}, "mockb": {"max_retries": 0}},
            "retrySweeps": {"enabled": true, "maxSweeps": 2, "sweepCooldownMs": 25}
        },
        "API_TIMEOUT_MS": 5000
    });
    let (app, state) = app_with_state(support::load_config(&config));

    let (status, _headers, body) = send(&app, &anthropic_body("test-model")).await;

    // The rejected tier is skipped silently by the final sweep, so only the
    // rate-limit signal remains and the terminal response is the 429.
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(
        hits_auth.load(Ordering::SeqCst),
        1,
        "deterministically rejected tier must not be re-attempted in later sweeps"
    );
    assert!(
        state
            .circuit_breaker
            .is_endpoint_auth_or_missing_open("mocka,test-model"),
        "401 must classify as EndpointAuthOrMissing"
    );
}

/// ORACLE-ROUTE-04 (negative control): a context-window rejection is
/// deliberately not memoized as a deterministic client fault, so later sweeps
/// re-attempt the same tier (a larger-context tier may still serve it).
#[tokio::test]
async fn oracle_route_04_negative_context_window_rejection_is_not_memoized() {
    if skip_if_localhost_bind_unavailable(
        "oracle_route_04_negative_context_window_rejection_is_not_memoized",
    ) {
        return;
    }
    let (url_context, hits_context) = support::spawn_fixed_upstream(
        400,
        json!({"error": {"message": "prompt is too long: context window exceeded"}}),
    )
    .await;
    let (url_limited, _hits_limited) = spawn_status_upstream(429, Some("1")).await;
    let config = json!({
        "Providers": [
            {
                "name": "mocka",
                "api_base_url": url_context,
                "api_key": "test-key",
                "models": ["test-model"]
            },
            {
                "name": "mockb",
                "api_base_url": url_limited,
                "api_key": "test-key",
                "models": ["test-model"]
            }
        ],
        "Router": {
            "default": "mocka,test-model",
            "tiers": ["mocka,test-model", "mockb,test-model"],
            "strictTierOrder": true,
            "tierRetries": {"mocka": {"max_retries": 0}, "mockb": {"max_retries": 0}},
            "retrySweeps": {"enabled": true, "maxSweeps": 2, "sweepCooldownMs": 25}
        },
        "API_TIMEOUT_MS": 5000
    });
    let (app, _state) = app_with_state(support::load_config(&config));

    let (status, _headers, body) = send(&app, &anthropic_body("test-model")).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {body}");
    assert!(
        hits_context.load(Ordering::SeqCst) >= 2,
        "context-window rejection must be re-attempted on later sweeps, got {}",
        hits_context.load(Ordering::SeqCst)
    );
}

/// ORACLE-ROUTE-04 (client-fault counterpart): a client-fault rejection is
/// refused with a 4xx, never the 500 reserved for plugin rejection.
#[tokio::test]
async fn oracle_route_04_client_fault_rejection_surfaces_4xx_not_500() {
    if skip_if_localhost_bind_unavailable(
        "oracle_route_04_client_fault_rejection_surfaces_4xx_not_500",
    ) {
        return;
    }
    let (url, hits) = support::spawn_fixed_upstream(200, json!({})).await;
    let (app, _state) = app_with_state(support::load_config(&single_tier_config(&url)));
    let request_body = anthropic_body("no-route-model");

    let (status, headers, body) =
        send_with_headers(&app, &request_body, &[("x-ccr-strict-model", "true")]).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
    assert_eq!(body["error"]["code"], "strict_model_requires_route");
    assert_eq!(headers["x-ccr-strict-model"], "true");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a client-fault rejection must not reach the upstream"
    );
}

/// ORACLE-ROUTE-05 (positive): an all-5xx cascade returns 503 with the
/// attempt/sweep summary and no rate-limit breakdown. The negative control is
/// ORACLE-ROUTE-02 above: a request that was only rate limited never reaches
/// this branch because `saw_non_rate_limit_failure` stays false.
#[tokio::test]
async fn oracle_route_05_exhausted_non_rate_limit_failures_return_503() {
    if skip_if_localhost_bind_unavailable(
        "oracle_route_05_exhausted_non_rate_limit_failures_return_503",
    ) {
        return;
    }
    let (url_a, hits_a) =
        support::spawn_fixed_upstream(500, json!({"error": {"message": "boom"}})).await;
    let (url_b, hits_b) =
        support::spawn_fixed_upstream(500, json!({"error": {"message": "boom"}})).await;
    let (app, _state) = app_with_state(support::load_config(&two_tier_config(&url_a, &url_b)));

    let (status, headers, body) = send(&app, &anthropic_body("test-model")).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {body}");
    assert_eq!(body["error"]["type"], "server_error");
    assert_eq!(body["error"]["code"], "service_unavailable");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("backend tier(s) failed"),
        "message must carry the attempt/sweep summary: {message}"
    );
    assert!(
        body["error"].get("details").is_none(),
        "a pure 5xx cascade has no rate-limit breakdown: {body}"
    );
    assert!(headers.contains_key("x-ccr-request-id"));
    assert_eq!(hits_a.load(Ordering::SeqCst), 1);
    assert_eq!(hits_b.load(Ordering::SeqCst), 1);
}

/// ORACLE-ROUTE-05 (positive, strict model): a strict-model failure keeps the
/// 503 status but reports `strict_model_unavailable` instead of the generic
/// exhaustion code.
#[tokio::test]
async fn oracle_route_05_strict_model_failure_keeps_503_strict_model_unavailable() {
    if skip_if_localhost_bind_unavailable(
        "oracle_route_05_strict_model_failure_keeps_503_strict_model_unavailable",
    ) {
        return;
    }
    let (url, hits) =
        support::spawn_fixed_upstream(500, json!({"error": {"message": "boom"}})).await;
    let (app, _state) = app_with_state(support::load_config(&single_tier_config(&url)));

    let (status, headers, body) = send(&app, &anthropic_body("strict:mock,test-model")).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {body}");
    assert_eq!(body["error"]["type"], "api_error");
    assert_eq!(body["error"]["code"], "strict_model_unavailable");
    assert_eq!(headers["x-ccr-strict-model"], "true");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// Domain 2: pinned prefix and learned reranking (ORACLE-ORDER)
// ---------------------------------------------------------------------------

/// ORACLE-ORDER-01 (positive): an explicit `provider,model` request always
/// attempts that route first, so a healthy pinned tier serves without the
/// default tier being contacted.
#[tokio::test]
async fn oracle_order_01_direct_pin_is_attempted_first() {
    if skip_if_localhost_bind_unavailable("oracle_order_01_direct_pin_is_attempted_first") {
        return;
    }
    let (url_default, hits_default) = spawn_status_upstream(429, Some("1")).await;
    let (url_pinned, hits_pinned) = support::spawn_fixed_upstream(200, json!({})).await;
    let config = direct_pin_config(&url_pinned, &url_default, false);
    let (app, _state) = app_with_state(support::load_config(&config));

    let (status, headers, body) = send(&app, &anthropic_body("mockb,test-model")).await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(headers["x-ccr-served-route"], "mockb,test-model");
    assert_eq!(hits_pinned.load(Ordering::SeqCst), 1);
    assert_eq!(
        hits_default.load(Ordering::SeqCst),
        0,
        "the pinned route must be attempted before the default tier"
    );
}

/// ORACLE-ORDER-01 (negative control): `ignoreDirect=true` logs and ignores
/// the direct pin, so the configured order is attempted and the default tier
/// is contacted before the pinned tier.
#[tokio::test]
async fn oracle_order_01_negative_ignore_direct_leaves_pin_unmoved() {
    if skip_if_localhost_bind_unavailable(
        "oracle_order_01_negative_ignore_direct_leaves_pin_unmoved",
    ) {
        return;
    }
    let (url_default, hits_default) = spawn_status_upstream(429, Some("1")).await;
    let (url_pinned, hits_pinned) = support::spawn_fixed_upstream(200, json!({})).await;
    let config = direct_pin_config(&url_pinned, &url_default, true);
    let (app, _state) = app_with_state(support::load_config(&config));

    let (status, headers, body) = send(&app, &anthropic_body("mockb,test-model")).await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(headers["x-ccr-served-route"], "mockb,test-model");
    assert_eq!(
        hits_default.load(Ordering::SeqCst),
        1,
        "ignoreDirect=true must leave the configured order untouched"
    );
    assert_eq!(hits_pinned.load(Ordering::SeqCst), 1);
}

/// ORACLE-ORDER-02 (positive): with `strictTierOrder`, tier attempt order is
/// the configured tier list even when the EWMA tracker has learned that the
/// first tier is far slower than the second.
#[tokio::test]
async fn oracle_order_02_strict_tier_order_matches_configured_order() {
    if skip_if_localhost_bind_unavailable(
        "oracle_order_02_strict_tier_order_matches_configured_order",
    ) {
        return;
    }
    let (url_slow, hits_slow) = support::spawn_fixed_upstream(200, json!({})).await;
    let (url_fast, hits_fast) = support::spawn_fixed_upstream(200, json!({})).await;
    let ewma = Arc::new(ccr_rust::routing::EwmaTracker::new());
    seed_ewma(&ewma);
    let state = ccr_rust::router::AppState::from_config(support::load_config(&ewma_order_config(
        &url_slow, &url_fast, true,
    )))
    .unwrap()
    .with_ewma_tracker(ewma);
    let app = support::base_routes().with_state(state);

    let (status, headers, body) = send(&app, &anthropic_body("test-model")).await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(headers["x-ccr-served-route"], "slow,test-model");
    assert_eq!(hits_slow.load(Ordering::SeqCst), 1);
    assert_eq!(
        hits_fast.load(Ordering::SeqCst),
        0,
        "strict tier order must not be reordered by EWMA latency"
    );
}

/// ORACLE-ORDER-02 (negative control): without `strictTierOrder`, EWMA
/// latency sorting may reorder the tail: the same measured state sends the
/// request to the fast tier first.
#[tokio::test]
async fn oracle_order_02_negative_ewma_reorders_tail_without_strict_tier_order() {
    if skip_if_localhost_bind_unavailable(
        "oracle_order_02_negative_ewma_reorders_tail_without_strict_tier_order",
    ) {
        return;
    }
    let (url_slow, hits_slow) = support::spawn_fixed_upstream(200, json!({})).await;
    let (url_fast, hits_fast) = support::spawn_fixed_upstream(200, json!({})).await;
    let ewma = Arc::new(ccr_rust::routing::EwmaTracker::new());
    seed_ewma(&ewma);
    let state = ccr_rust::router::AppState::from_config(support::load_config(&ewma_order_config(
        &url_slow, &url_fast, false,
    )))
    .unwrap()
    .with_ewma_tracker(ewma);
    let app = support::base_routes().with_state(state);

    let (status, headers, body) = send(&app, &anthropic_body("test-model")).await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(headers["x-ccr-served-route"], "fast,test-model");
    assert_eq!(
        hits_slow.load(Ordering::SeqCst),
        0,
        "without strictTierOrder the EWMA ordering may put the fast tier first"
    );
    assert_eq!(hits_fast.load(Ordering::SeqCst), 1);
}

/// ORACLE-ORDER-03 (positive, pinned_prefix_len = 1): a direct pin stays at
/// slot 0 while the dynamic scorer reorders the unpinned tail, and the
/// negative control (scorer disabled) proves the tail actually moved.
#[tokio::test]
async fn oracle_order_03_pinned_prefix_len_one_survives_dynamic_reorder() {
    if skip_if_localhost_bind_unavailable(
        "oracle_order_03_pinned_prefix_len_one_survives_dynamic_reorder",
    ) {
        return;
    }
    let (url_b, _) = spawn_status_upstream(429, Some("1")).await;
    let (url_c, _) = spawn_status_upstream(429, Some("1")).await;
    let (url_d, _) = spawn_status_upstream(429, Some("1")).await;
    let config_for = |dynamic_enabled: bool| {
        json!({
            "Providers": [
                {
                    "name": "mockb",
                    "api_base_url": url_b,
                    "api_key": "test-key",
                    "models": ["test-model"]
                },
                {
                    "name": "mockc",
                    "api_base_url": url_c,
                    "api_key": "test-key",
                    "models": ["test-model"]
                },
                {
                    "name": "mockd",
                    "api_base_url": url_d,
                    "api_key": "test-key",
                    "models": ["test-model"]
                }
            ],
            "Router": {
                "default": "mockc,test-model",
                "tiers": ["mockc,test-model", "mockd,test-model", "mockb,test-model"],
                "strictTierOrder": true,
                "tierRetries": {
                    "mockb": {"max_retries": 0},
                    "mockc": {"max_retries": 0},
                    "mockd": {"max_retries": 0}
                },
                "retrySweeps": {"enabled": false},
                "dynamicOrder": {
                    "enabled": dynamic_enabled,
                    "tiers": [
                        {"route": "mockc,test-model", "baseWeight": 0.01},
                        {"route": "mockd,test-model", "baseWeight": 100.0},
                        {"route": "mockb,test-model", "baseWeight": 0.01}
                    ]
                }
            },
            "API_TIMEOUT_MS": 5000
        })
    };

    // Positive: the favored later candidate (mockd) moves ahead of mockc in
    // the unpinned tail while the direct pin holds slot 0.
    let (app, _state) = app_with_state(support::load_config(&config_for(true)));
    let (status, _headers, body) = send(&app, &anthropic_body("mockb,test-model")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(
        details_routes(&body),
        vec!["mockb,test-model", "mockd,test-model", "mockc,test-model"],
        "pinned slot 0 must hold while the dynamic scorer reorders the tail"
    );

    // Negative control: with the scorer disabled the configured tail order is
    // preserved, proving the reorder above came from the dynamic scorer.
    let (app, _state) = app_with_state(support::load_config(&config_for(false)));
    let (status, _headers, body) = send(&app, &anthropic_body("mockb,test-model")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(
        details_routes(&body),
        vec!["mockb,test-model", "mockc,test-model", "mockd,test-model"]
    );
}

/// ORACLE-ORDER-03 (positive, pinned_prefix_len = 2): a web-search pin plus
/// an explicit direct pin hold slots 0 and 1 while the dynamic scorer
/// reorders the remaining tail.
#[tokio::test]
async fn oracle_order_03_pinned_prefix_len_two_survives_dynamic_reorder() {
    if skip_if_localhost_bind_unavailable(
        "oracle_order_03_pinned_prefix_len_two_survives_dynamic_reorder",
    ) {
        return;
    }
    let (url_a, _) = spawn_status_upstream(429, Some("1")).await;
    let (url_b, _) = spawn_status_upstream(429, Some("1")).await;
    let (url_c, _) = spawn_status_upstream(429, Some("1")).await;
    let (url_d, _) = spawn_status_upstream(429, Some("1")).await;
    let config_for = |dynamic_enabled: bool| {
        json!({
            "Providers": [
                {
                    "name": "mocka",
                    "api_base_url": url_a,
                    "api_key": "test-key",
                    "models": ["test-model"]
                },
                {
                    "name": "mockb",
                    "api_base_url": url_b,
                    "api_key": "test-key",
                    "models": ["test-model"]
                },
                {
                    "name": "mockc",
                    "api_base_url": url_c,
                    "api_key": "test-key",
                    "models": ["test-model"]
                },
                {
                    "name": "mockd",
                    "api_base_url": url_d,
                    "api_key": "test-key",
                    "models": ["test-model"]
                }
            ],
            "Router": {
                "default": "mockc,test-model",
                "tiers": ["mockc,test-model", "mockd,test-model", "mockb,test-model"],
                "strictTierOrder": true,
                "webSearch": {"enabled": true, "searchProvider": "mocka,test-model"},
                "tierRetries": {
                    "mocka": {"max_retries": 0},
                    "mockb": {"max_retries": 0},
                    "mockc": {"max_retries": 0},
                    "mockd": {"max_retries": 0}
                },
                "retrySweeps": {"enabled": false},
                "dynamicOrder": {
                    "enabled": dynamic_enabled,
                    "tiers": [
                        {"route": "mocka,test-model", "baseWeight": 0.01},
                        {"route": "mockb,test-model", "baseWeight": 0.01},
                        {"route": "mockc,test-model", "baseWeight": 0.01},
                        {"route": "mockd,test-model", "baseWeight": 100.0}
                    ]
                }
            },
            "API_TIMEOUT_MS": 5000
        })
    };
    let mut request = anthropic_body("mockb,test-model");
    request["messages"][0]["content"] = json!("hello [search]");

    // Positive: slots 0 (web search) and 1 (direct pin) hold while the
    // favored mockd moves ahead of mockc in the remaining tail.
    let (app, _state) = app_with_state(support::load_config(&config_for(true)));
    let (status, _headers, body) = send(&app, &request).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(
        details_routes(&body),
        vec![
            "mocka,test-model",
            "mockb,test-model",
            "mockd,test-model",
            "mockc,test-model"
        ],
        "the two-entry pinned prefix must hold while the tail reorders"
    );

    // Negative control: scorer disabled keeps the configured tail order.
    let (app, _state) = app_with_state(support::load_config(&config_for(false)));
    let (status, _headers, body) = send(&app, &request).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(
        details_routes(&body),
        vec![
            "mocka,test-model",
            "mockb,test-model",
            "mockc,test-model",
            "mockd,test-model"
        ]
    );
}

/// ORACLE-ORDER-03 (negative control): the dynamic pinned-prefix relaxation
/// applies only to a friendly alias resolving to the default tier; an
/// explicit `provider,model` pin is never relaxed, even when the dynamic
/// scorer favors a later tier.
#[tokio::test]
async fn oracle_order_03_negative_explicit_pin_is_never_dynamically_relaxed() {
    if skip_if_localhost_bind_unavailable(
        "oracle_order_03_negative_explicit_pin_is_never_dynamically_relaxed",
    ) {
        return;
    }
    let (url_a, _) = spawn_status_upstream(429, Some("1")).await;
    let (url_b, _) = spawn_status_upstream(429, Some("1")).await;
    let config = json!({
        "Providers": [
            {
                "name": "mocka",
                "api_base_url": url_a,
                "api_key": "test-key",
                "models": ["test-model"]
            },
            {
                "name": "mockb",
                "api_base_url": url_b,
                "api_key": "test-key",
                "models": ["test-model"]
            }
        ],
        "Router": {
            "default": "mocka,test-model",
            "tiers": ["mocka,test-model", "mockb,test-model"],
            "strictTierOrder": true,
            "tierRetries": {"mocka": {"max_retries": 0}, "mockb": {"max_retries": 0}},
            "retrySweeps": {"enabled": false},
            "dynamicOrder": {
                "enabled": true,
                "tiers": [
                    {"route": "mocka,test-model", "baseWeight": 0.01},
                    {"route": "mockb,test-model", "baseWeight": 100.0}
                ]
            }
        },
        "API_TIMEOUT_MS": 5000
    });

    // Explicit provider,model pin: never relaxed, so slot 0 holds.
    let (app, _state) = app_with_state(support::load_config(&config));
    let (status, _headers, body) = send(&app, &anthropic_body("mocka,test-model")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(
        details_routes(&body),
        vec!["mocka,test-model", "mockb,test-model"],
        "an explicit provider,model pin must never be relaxed"
    );

    // Friendly alias to the default tier: the relaxation unpins slot 0, so
    // the dynamic scorer may move the favored tier to the front.
    let mut alias_config = config.clone();
    alias_config["Router"]["modelAliases"] = json!({"ccr-primary": "mocka,test-model"});
    let (app, _state) = app_with_state(support::load_config(&alias_config));
    let (status, _headers, body) = send(&app, &anthropic_body("ccr-primary")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(
        details_routes(&body),
        vec!["mockb,test-model", "mocka,test-model"],
        "a friendly alias resolving to the default tier is relaxable"
    );
}

/// ORACLE-ORDER-04 (positive): the router stays functional with more than 32
/// configured tiers; the configured head still serves the request.
#[tokio::test]
async fn oracle_order_04_router_stays_functional_with_more_than_32_tiers() {
    if skip_if_localhost_bind_unavailable(
        "oracle_order_04_router_stays_functional_with_more_than_32_tiers",
    ) {
        return;
    }
    let (url, hits) = support::spawn_fixed_upstream(200, json!({})).await;
    let mut providers = Vec::new();
    let mut tiers = Vec::new();
    for idx in 0..33 {
        providers.push(json!({
            "name": format!("p{idx:02}"),
            "api_base_url": url,
            "api_key": "test-key",
            "models": ["test-model"]
        }));
        tiers.push(json!(format!("p{idx:02},test-model")));
    }
    let config = json!({
        "Providers": providers,
        "Router": {
            "default": "p00,test-model",
            "tiers": tiers,
            "strictTierOrder": true,
            "tierRetries": {"p00": {"max_retries": 0}},
            "retrySweeps": {"enabled": false}
        },
        "API_TIMEOUT_MS": 5000
    });
    let (app, _state) = app_with_state(support::load_config(&config));

    let (status, headers, body) = send(&app, &anthropic_body("test-model")).await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(headers["x-ccr-served-route"], "p00,test-model");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// ORACLE-ORDER-03 (GP mechanism, pinned_prefix_len = 2): the fitted
/// surrogate may reorder only positions at or after the pinned prefix; the
/// prefix itself is clamped and never moved.
#[cfg(feature = "gp")]
#[test]
fn oracle_order_03_gp_pinned_prefix_is_clamped_and_never_moved() {
    let tiers = gp_tiers(12);
    let ordered = gp_ordered(12);
    let router = fitted_router(&tiers, 8, 3, 9);

    let plan = router.plan_rerank_features(&ordered, &gp_input(), &gp_config(), 0, 16, 2);
    let names: Vec<String> = plan.ordered.iter().map(|(tier, _)| tier.clone()).collect();

    assert_eq!(names[0], "mock,m0", "pinned slot 0 must never move");
    assert_eq!(names[1], "mock,m1", "pinned slot 1 must never move");
    assert_eq!(
        names[2], "mock,m9",
        "the favored later candidate must move to the front of the tail"
    );
    assert_eq!(
        names[9], "mock,m3",
        "the disfavored candidate must sink to the end of the reranked window"
    );
    assert_eq!(names[10], "mock,m10", "positions past the window stay put");
    assert_eq!(names[11], "mock,m11", "positions past the window stay put");
}

/// ORACLE-ORDER-04 (positive): only the first 32 configured tiers receive a
/// GP feature index. With 40 tiers the tail beyond slot 32 is never assigned
/// an index and stays in fallback order even when the surrogate is fitted.
#[cfg(feature = "gp")]
#[test]
fn oracle_order_04_gp_never_assigns_backend_index_past_32_slots() {
    let tiers = gp_tiers(40);
    let ordered = gp_ordered(40);
    let router = fitted_router(&tiers, 40, 0, 31);

    let plan = router.plan_rerank_features(&ordered, &gp_input(), &gp_config(), 0, 16, 0);
    let names: Vec<String> = plan.ordered.iter().map(|(tier, _)| tier.clone()).collect();

    assert_eq!(names.len(), 40);
    assert_eq!(
        names[0], "mock,m31",
        "the favored indexed tier must rank first"
    );
    assert_eq!(
        names[31], "mock,m0",
        "the disfavored indexed tier must rank last inside the 32-slot window"
    );
    for (idx, name) in names.iter().enumerate().skip(32) {
        assert_eq!(
            name,
            &format!("mock,m{idx}"),
            "tail tier {idx} has no GP feature index and must stay in fallback order"
        );
    }
}

/// ORACLE-ORDER-04 (positive): `maxCandidates` caps the reranked window; a
/// window smaller than the unpinned tail leaves every position beyond the
/// cap untouched.
#[cfg(feature = "gp")]
#[test]
fn oracle_order_04_gp_max_candidates_caps_reranked_window_cleanly() {
    let tiers = gp_tiers(40);
    let ordered = gp_ordered(40);
    let router = fitted_router(&tiers, 4, 0, 3);

    let plan = router.plan_rerank_features(&ordered, &gp_input(), &gp_config(), 0, 16, 0);
    let names: Vec<String> = plan.ordered.iter().map(|(tier, _)| tier.clone()).collect();

    assert_eq!(
        names[0], "mock,m3",
        "the favored tier inside the cap ranks first"
    );
    assert_eq!(
        names[1], "mock,m1",
        "uncapped window stays canonical inside ties"
    );
    assert_eq!(
        names[2], "mock,m2",
        "uncapped window stays canonical inside ties"
    );
    assert_eq!(
        names[3], "mock,m0",
        "the disfavored tier ranks last in the window"
    );
    for (idx, name) in names.iter().enumerate().skip(4) {
        assert_eq!(
            name,
            &format!("mock,m{idx}"),
            "position {idx} is beyond maxCandidates and must not be reranked"
        );
    }
}

/// ORACLE-ORDER-04 (negative control): an unfitted surrogate returns the
/// incoming order unchanged, so a cold process does not reorder.
#[cfg(feature = "gp")]
#[test]
fn oracle_order_04_negative_unfitted_surrogate_keeps_incoming_order() {
    let tiers = gp_tiers(40);
    let ordered = gp_ordered(40);
    let router = GpRequestRouter::new(
        GpRoutingRuntimeConfig {
            enabled: true,
            max_candidates: 40,
            ..GpRoutingRuntimeConfig::default()
        },
        &tiers,
    );

    let plan = router.plan_rerank_features(&ordered, &gp_input(), &gp_config(), 0, 16, 0);

    assert_eq!(plan.ordered, ordered, "a cold surrogate must not reorder");
}

/// ORACLE-ORDER-05 (positive): a sticky conversation keeps its preferred
/// provider first within the fallback tail while the direct pin holds slot 0.
#[tokio::test]
async fn oracle_order_05_sticky_session_partitions_only_fallback_tail() {
    if skip_if_localhost_bind_unavailable(
        "oracle_order_05_sticky_session_partitions_only_fallback_tail",
    ) {
        return;
    }
    let (url_a, _) = spawn_status_upstream(429, Some("1")).await;
    let (url_b, _) = spawn_status_upstream(429, Some("1")).await;
    let (url_c, _) = spawn_status_upstream(429, Some("1")).await;
    let (app, state) = app_with_state(support::load_config(&sticky_config(&url_a, &url_b, &url_c)));
    state.sticky_sessions.remember(&sticky_key(), "mockc");

    let (status, _headers, body) = send(&app, &sticky_body()).await;

    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(
        details_routes(&body),
        vec!["mocka,test-model", "mockc,test-model", "mockb,test-model"],
        "the direct pin must hold slot 0 while the preferred provider leads the tail"
    );
}

/// ORACLE-ORDER-05 (negative control): an unknown preference and an empty
/// conversation key both return without mutating the order.
#[tokio::test]
async fn oracle_order_05_negative_unknown_preference_or_empty_key_keeps_order() {
    if skip_if_localhost_bind_unavailable(
        "oracle_order_05_negative_unknown_preference_or_empty_key_keeps_order",
    ) {
        return;
    }
    let (url_a, _) = spawn_status_upstream(429, Some("1")).await;
    let (url_b, _) = spawn_status_upstream(429, Some("1")).await;
    let (url_c, _) = spawn_status_upstream(429, Some("1")).await;
    let (app, state) = app_with_state(support::load_config(&sticky_config(&url_a, &url_b, &url_c)));
    state.sticky_sessions.remember(&sticky_key(), "nonexistent");

    let (status, _headers, body) = send(&app, &sticky_body()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(
        details_routes(&body),
        vec!["mocka,test-model", "mockb,test-model", "mockc,test-model"],
        "an unknown preference must not mutate the order"
    );

    // No `system` field means no conversation key at all: same configured order.
    let mut no_system = sticky_body();
    no_system.as_object_mut().unwrap().remove("system");
    let (status, _headers, body) = send(&app, &no_system).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(
        details_routes(&body),
        vec!["mocka,test-model", "mockb,test-model", "mockc,test-model"],
        "an empty conversation key must not mutate the order"
    );
}

// ---------------------------------------------------------------------------
// Domain 3: rate-limit backoff and Retry-After bounds (ORACLE-RL)
// ---------------------------------------------------------------------------

/// ORACLE-RL-01 (positive + negative, 20s boundary): a route with a success
/// inside the 20s starvation window keeps flat one-second pacing on isolated
/// 429s; once the last success is older than 20s the same route escalates
/// its local backoff up to the 60s ceiling.
#[test]
fn oracle_rl_01_starvation_threshold_gates_backoff_escalation() {
    let tracker = RateLimitTracker::new();
    let tier = "prov,model";

    // Inside the starvation window: repeated 429s stay flat at 1s.
    tracker.record_success(tier, Some(10), None);
    for _ in 0..5 {
        tracker.record_429(tier, None);
        let remaining = tracker.backoff_remaining(tier).expect("active backoff");
        assert!(
            remaining <= Duration::from_secs(1),
            "isolated 429s on an admitted route must stay flat, got {remaining:?}"
        );
    }

    // Cross the 20s boundary: the route is now starved, so successive 429s
    // escalate instead of pacing. The escalation counter carries across the
    // boundary, so the first starved 429 may already exceed the flat 1s.
    std::thread::sleep(Duration::from_millis(20_100));
    tracker.record_429(tier, None);
    let first = tracker.backoff_remaining(tier).expect("active backoff");
    assert!(
        first <= Duration::from_secs(2),
        "the first starved 429 must still be near the flat pacing, got {first:?}"
    );
    tracker.record_429(tier, None);
    let second = tracker.backoff_remaining(tier).expect("active backoff");
    assert!(
        second > first && second <= Duration::from_secs(4),
        "a starved route must escalate on successive 429s, got {first:?} then {second:?}"
    );

    // Repeated starved 429s climb to MAX_LOCAL_BACKOFF.
    for _ in 0..5 {
        tracker.record_429(tier, None);
    }
    let ceiling = tracker.backoff_remaining(tier).expect("active backoff");
    assert!(
        ceiling <= Duration::from_secs(60) && ceiling > Duration::from_secs(59),
        "starved escalation must stop at the 60s ceiling, got {ceiling:?}"
    );
    assert!(tracker.should_skip_tier(tier, false));
}

/// ORACLE-RL-02 (positive): a server-directed `Retry-After: 120` cools the
/// route for 60s, not 120s.
#[test]
fn oracle_rl_02_retry_after_120_capped_at_60_seconds() {
    let tracker = RateLimitTracker::new();
    tracker.record_429("prov,model", Some(Duration::from_secs(120)));

    let remaining = tracker
        .backoff_remaining("prov,model")
        .expect("active backoff");
    assert!(
        remaining <= Duration::from_secs(60),
        "120s Retry-After must be capped at 60s, got {remaining:?}"
    );
    assert!(
        remaining > Duration::from_secs(59),
        "the capped backoff must still be a full window, got {remaining:?}"
    );
    assert!(tracker.should_skip_tier("prov,model", false));
}

/// ORACLE-RL-02 (negative control): a server-directed `Retry-After: 5` cools
/// the route for 5s rather than inflating to the 60s ceiling.
#[test]
fn oracle_rl_02_negative_retry_after_5_honored_verbatim() {
    let tracker = RateLimitTracker::new();
    tracker.record_429("prov,model", Some(Duration::from_secs(5)));

    let remaining = tracker
        .backoff_remaining("prov,model")
        .expect("active backoff");
    assert!(
        remaining <= Duration::from_secs(5) && remaining > Duration::from_secs(4),
        "5s Retry-After must be honored verbatim, got {remaining:?}"
    );
    assert!(tracker.should_skip_tier("prov,model", false));
}

/// ORACLE-RL-02 (parsing edges): `Retry-After` parsing treats zero as an
/// immediately expired window, and negative, malformed, and HTTP-date values
/// as absent guidance (local 1s backoff), while large values are capped at
/// 60s. The client-facing terminal `Retry-After` keeps its 1s floor.
#[tokio::test]
async fn oracle_rl_02_retry_after_header_parsing_edges() {
    if skip_if_localhost_bind_unavailable("oracle_rl_02_retry_after_header_parsing_edges") {
        return;
    }
    let cases: [(&'static str, Option<u64>); 6] = [
        ("0", None),
        ("-3", Some(1_000)),
        ("not-a-number", Some(1_000)),
        ("Wed, 21 Oct 2015 07:28:00 GMT", Some(1_000)),
        ("120", Some(60_000)),
        ("5", Some(5_000)),
    ];
    for (header_value, expected_ms) in cases {
        let (url, hits) = spawn_status_upstream(429, Some(header_value)).await;
        let (app, state) = app_with_state(support::load_config(&single_tier_config(&url)));

        let (status, headers, body) = tokio::time::timeout(
            Duration::from_secs(5),
            send(&app, &anthropic_body("test-model")),
        )
        .await
        .expect("the deferred request must be rejected, not waited on");

        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "case {header_value:?}: {body}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "case {header_value:?}: exactly one upstream attempt"
        );
        let retry_after = retry_after_seconds(&headers);
        assert!(
            retry_after >= 1,
            "case {header_value:?}: floor is 1s, got {retry_after}"
        );

        let remaining = state.ratelimit_tracker.backoff_remaining("mock,test-model");
        match expected_ms {
            None => assert!(
                remaining.is_none(),
                "case {header_value:?}: zero Retry-After must expire immediately, got {remaining:?}"
            ),
            Some(expected_ms) => {
                let remaining = remaining
                    .unwrap_or_else(|| panic!("case {header_value:?}: expected an active backoff"));
                assert!(
                    remaining <= Duration::from_millis(expected_ms)
                        && remaining > Duration::from_millis(expected_ms.saturating_sub(500)),
                    "case {header_value:?}: expected ~{expected_ms}ms of backoff, got {remaining:?}"
                );
            }
        }
    }
}

/// ORACLE-RL-03 (positive + negative): rate-limit state is keyed by the full
/// `provider,model` route, so a 429 on one model never skips its sibling on
/// the same provider, while a later request for the rate-limited model alone
/// observes the active backoff and records `rate_limited` in the terminal 429
/// details without another upstream hit.
#[tokio::test]
async fn oracle_rl_03_per_route_keying_isolates_sibling_models() {
    if skip_if_localhost_bind_unavailable("oracle_rl_03_per_route_keying_isolates_sibling_models") {
        return;
    }
    let (url, limited_hits, ok_hits) = spawn_model_aware_upstream("model-a").await;
    let config = json!({
        "Providers": [{
            "name": "mock",
            "api_base_url": url,
            "api_key": "test-key",
            "models": ["model-a", "model-b"]
        }],
        "Router": {
            "default": "mock,model-a",
            "tiers": ["mock,model-a"],
            "strictTierOrder": true,
            "tierRetries": {"mock": {"max_retries": 0}},
            "retrySweeps": {"enabled": false}
        },
        "API_TIMEOUT_MS": 5000
    });
    let (app, state) = app_with_state(support::load_config(&config));

    // model-a's 429 sets a backoff keyed by its full route only.
    let (status, _headers, body) = send(&app, &anthropic_body("mock,model-a")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(limited_hits.load(Ordering::SeqCst), 1);
    assert!(state.ratelimit_tracker.has_backoff("mock,model-a"));

    // Positive: the sibling model on the same provider is not skipped.
    let (status, headers, body) = send(&app, &anthropic_body("mock,model-b")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(headers["x-ccr-served-route"], "mock,model-b");
    assert_eq!(ok_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        limited_hits.load(Ordering::SeqCst),
        1,
        "the sibling model must not be skipped by model-a's backoff"
    );

    // Negative control: model-a alone observes the active backoff window and
    // records `rate_limited` in the terminal 429 details with no new hit.
    let (status, _headers, body) = send(&app, &anthropic_body("mock,model-a")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(
        limited_hits.load(Ordering::SeqCst),
        1,
        "the rate-limited model must be skipped before dispatch"
    );
    let details = body["error"]["details"].as_array().expect("details array");
    assert_eq!(details[0]["route"], "mock,model-a");
    assert_eq!(details[0]["reason"], "rate_limited");
}

/// ORACLE-RL-04 (positive): an in-flight request that snapshotted the route
/// generation before a 429 cannot erase the newer backoff when it finishes
/// cleanly; a current-generation success still clears it.
#[test]
fn oracle_rl_04_stale_generation_success_preserves_newer_backoff() {
    let tracker = RateLimitTracker::new();
    let tier = "prov,model";

    let seen_generation = tracker.generation(tier);
    tracker.record_429(tier, Some(Duration::from_secs(30)));
    assert!(tracker.has_backoff(tier));

    tracker.record_success_if_current(tier, seen_generation, Some(5), None);
    assert!(
        tracker.has_backoff(tier),
        "a success from before the 429 must not clear the newer backoff"
    );
    assert!(tracker.should_skip_tier(tier, true));

    // Control: a success from the current generation clears the backoff.
    let current_generation = tracker.generation(tier);
    tracker.record_success_if_current(tier, current_generation, Some(5), None);
    assert!(
        !tracker.has_backoff(tier),
        "a current-generation success must clear the backoff"
    );
}

/// ORACLE-RL-04 (negative control): quota metadata is still updated even
/// when the stale success does not clear backoff.
#[test]
fn oracle_rl_04_negative_quota_metadata_updated_on_stale_success() {
    let tracker = RateLimitTracker::new();
    let tier = "prov,model";

    let seen_generation = tracker.generation(tier);
    tracker.record_429(tier, Some(Duration::from_secs(1)));
    let reset_at = Instant::now() + Duration::from_secs(60);
    tracker.record_success_if_current(tier, seen_generation, Some(0), Some(reset_at));

    assert!(
        tracker.has_backoff(tier),
        "the stale success must not clear the active backoff"
    );

    // Once the 1s backoff expires, the stale success's `remaining: 0`
    // metadata still gates the route when headers are honored.
    std::thread::sleep(Duration::from_millis(1_100));
    assert!(
        !tracker.has_backoff(tier),
        "the 1s backoff must have expired"
    );
    assert!(
        tracker.should_skip_tier(tier, true),
        "quota metadata from the stale success must still be applied"
    );
    assert!(
        !tracker.should_skip_tier(tier, false),
        "quota metadata is informational when headers are not honored"
    );
}
