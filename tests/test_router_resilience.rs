// SPDX-License-Identifier: AGPL-3.0-or-later
//! Discriminating integration tests for router resilience synthesis:
//! terminal 429 vs 503 classification across rate limits, deterministic
//! rejections, and AIMD admission deferral; EWMA pollution bounds; and the
//! `x-ccr-request-id` / `x-ccr-served-route` response headers.

use axum::http::StatusCode;
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use support::{
    load_config, skip_if_localhost_bind_unavailable, spawn_blocking_upstream, spawn_fixed_upstream,
};
mod support;

type Observed = (StatusCode, axum::http::HeaderMap, Value);

async fn send(app: &Router, uri: &'static str, body: Value) -> Observed {
    support::send_json_with_headers(app, uri, &body).await
}

fn anthropic_body() -> Value {
    json!({
        "model": "test-model",
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 16
    })
}

fn chat_body() -> Value {
    json!({
        "model": "test-model",
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 16,
        "stream": false
    })
}

fn responses_body() -> Value {
    json!({
        "model": "test-model",
        "input": [{"type": "message", "role": "user",
                   "content": [{"type": "input_text", "text": "hello"}]}],
        "stream": false
    })
}

fn app_with_state(state: ccr_rust::router::AppState) -> Router {
    support::base_routes()
        .route("/v1/responses", post(ccr_rust::router::handle_responses))
        .with_state(state)
}

fn build_app(config_json: Value) -> (Router, ccr_rust::router::AppState) {
    let state = ccr_rust::router::AppState::from_config(load_config(&config_json)).unwrap();
    let router = app_with_state(state.clone());
    (router, state)
}

fn two_provider_config(first_url: &str, second_url: Option<&str>, sweeps: Value) -> Value {
    let mut providers = vec![json!({
        "name": "mocka",
        "api_base_url": first_url,
        "api_key": "test-key",
        "models": ["test-model"]
    })];
    if let Some(url) = second_url {
        providers.push(json!({
            "name": "mockb",
            "api_base_url": url,
            "api_key": "test-key",
            "models": ["test-model"]
        }));
    }
    let mut tiers = vec![json!("mocka,test-model")];
    if second_url.is_some() {
        tiers.push(json!("mockb,test-model"));
    }
    json!({
        "Providers": providers,
        "Router": {
            "default": "mocka,test-model",
            "tiers": tiers,
            "strictTierOrder": true,
            "tierRetries": {"mocka": {"max_retries": 0}, "mockb": {"max_retries": 0}},
            "retrySweeps": sweeps
        },
        "API_TIMEOUT_MS": 5000
    })
}

/// A 429 primary with an open endpoint-auth fallback must synthesize the
/// terminal 429, not mask it behind a 503: the open 402 circuit is skipped
/// silently and contributes no non-rate-limit failure signal.
#[tokio::test]
async fn rate_limited_primary_open_endpoint_auth_fallback_synthesizes_429() {
    if skip_if_localhost_bind_unavailable("rate_limited_primary_open_endpoint_auth_fallback") {
        return;
    }
    let (limited_url, limited_hits) = spawn_fixed_upstream(429, json!({"error": {}})).await;
    let (auth_url, auth_hits) = spawn_fixed_upstream(402, json!({"error": {}})).await;
    let breaker = Arc::new(ccr_rust::circuit_breaker::CircuitBreaker::new());
    breaker.record_failure(
        "mockb,test-model",
        ccr_rust::circuit_breaker::CircuitFailureKind::EndpointAuthOrMissing,
    );
    let state = ccr_rust::router::AppState::from_config(load_config(&two_provider_config(
        &limited_url,
        Some(&auth_url),
        json!({"enabled": false}),
    )))
    .unwrap()
    .with_circuit_breaker(breaker);
    let router = app_with_state(state);

    let (status, headers, body) = send(&router, "/v1/messages", anthropic_body()).await;

    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(body["error"]["code"], "rate_limited");
    assert!(
        headers.contains_key("retry-after"),
        "terminal 429 must carry Retry-After"
    );
    assert_eq!(limited_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        auth_hits.load(Ordering::SeqCst),
        0,
        "open endpoint-auth fallback must not be hammered"
    );
    assert!(headers.contains_key("x-ccr-request-id"));
}

/// Pure admission deferral is a rate-limit-shaped signal: the terminal
/// response is 429 with a meaningful Retry-After, not a 503.
#[tokio::test]
async fn pure_admission_deferral_synthesizes_429_with_retry_after() {
    if skip_if_localhost_bind_unavailable("pure_admission_deferral_synthesizes_429") {
        return;
    }
    let (slow_url, started, release) = spawn_blocking_upstream().await;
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
    let state = ccr_rust::router::AppState::from_config(load_config(&config)).unwrap();
    let router = app_with_state(state);
    let content = "The quick brown fox jumps over the lazy dog. ".repeat(400);
    let mut big_body = anthropic_body();
    big_body["messages"][0]["content"] = json!(content.clone());

    let first = tokio::spawn({
        let router = router.clone();
        async move { send(&router, "/v1/messages", big_body).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
        .await
        .expect("first request should reach the blocking upstream");

    let (status, headers, body) = send(&router, "/v1/messages", anthropic_body()).await;
    release.notify_one();
    let (first_status, _, _) = first.await.unwrap();

    assert_eq!(first_status, StatusCode::OK);
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert_eq!(body["error"]["code"], "rate_limited");
    assert_eq!(body["error"]["details"][0]["reason"], "admission_deferred");
    // No tier was actually rate limited, so the rate-limited header is
    // omitted rather than published as an empty list; the union header
    // stays, and the deferred detail carries the uniform null hint.
    assert!(
        !headers.contains_key("x-ccr-rate-limited-tiers"),
        "headers: {headers:?}"
    );
    assert!(headers.contains_key("x-ccr-deferred-tiers"));
    assert!(headers.contains_key("x-ccr-exhausted-tiers"));
    assert!(body["error"]["details"][0]["retry_after_ms"].is_null());
    let retry_after: u64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!(
        retry_after >= 1,
        "Retry-After floor of 1s, got {retry_after}"
    );
    assert!(headers.contains_key("x-ccr-request-id"));
}

/// Pure deterministic rejections keep their 503 classification: a 402-only
/// cascade with zero rate-limit or deferral signals must not synthesize 429.
#[tokio::test]
async fn pure_402_cascade_still_synthesizes_503() {
    if skip_if_localhost_bind_unavailable("pure_402_cascade_still_synthesizes_503") {
        return;
    }
    let (url, hits) = spawn_fixed_upstream(402, json!({"error": {}})).await;
    let (router, _state) = build_app(two_provider_config(&url, None, json!({"enabled": false})));

    let (status, headers, body) = send(&router, "/v1/messages", anthropic_body()).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {body}");
    assert_eq!(body["error"]["code"], "service_unavailable");
    assert!(!headers.contains_key("retry-after"));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(headers.contains_key("x-ccr-request-id"));
}

/// A mixed cascade (one tier 429, another 500) keeps its 503 status, but the
/// rate-limit breakdown must survive in `details`, and the response must name
/// the route the request reached last.
#[tokio::test]
async fn mixed_failure_keeps_rate_limit_details_on_the_503() {
    if skip_if_localhost_bind_unavailable("mixed_failure_keeps_rate_limit_details") {
        return;
    }
    let (limited_url, limited_hits) = spawn_fixed_upstream(429, json!({"error": {}})).await;
    let (error_url, error_hits) = spawn_fixed_upstream(500, json!({"error": {}})).await;
    let (router, _state) = build_app(two_provider_config(
        &limited_url,
        Some(&error_url),
        json!({"enabled": false}),
    ));

    let (status, headers, body) = send(&router, "/v1/messages", anthropic_body()).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {body}");
    assert_eq!(body["error"]["code"], "service_unavailable");
    let details = body["error"]["details"].as_array().expect("details array");
    assert!(
        details
            .iter()
            .any(|detail| detail["reason"] == "rate_limited"
                && detail["route"] == "mocka,test-model"),
        "details: {details:?}"
    );
    // The route the request reached last is named for the operator.
    assert_eq!(headers["x-ccr-served-route"], "mockb,test-model");
    assert_eq!(limited_hits.load(Ordering::SeqCst), 1);
    assert_eq!(error_hits.load(Ordering::SeqCst), 1);
}

/// Fast deterministic failures and 429s must not feed the EWMA tracker a
/// full-timeout sample; a 500 keeps recording failure latency.
#[tokio::test]
async fn fast_rejections_do_not_pollute_latency_ewma() {
    if skip_if_localhost_bind_unavailable("fast_rejections_do_not_pollute_latency_ewma") {
        return;
    }
    let (auth_url, _) = spawn_fixed_upstream(402, json!({"error": {}})).await;
    let (router, state) = build_app(two_provider_config(
        &auth_url,
        None,
        json!({"enabled": false}),
    ));
    let (status, _, _) = send(&router, "/v1/messages", anthropic_body()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        state.ewma_tracker.get_latency("mocka").is_none(),
        "fast 402 must not record a latency failure sample"
    );

    let (limited_url, _) = spawn_fixed_upstream(429, json!({"error": {}})).await;
    let (router, state) = build_app(two_provider_config(
        &limited_url,
        None,
        json!({"enabled": false}),
    ));
    let (status, _, _) = send(&router, "/v1/messages", anthropic_body()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        state.ewma_tracker.get_latency("mocka").is_none(),
        "429 must not record a latency failure sample"
    );

    let (error_url, _) = spawn_fixed_upstream(500, json!({"error": {}})).await;
    let (router, state) = build_app(two_provider_config(
        &error_url,
        None,
        json!({"enabled": false}),
    ));
    let (status, _, _) = send(&router, "/v1/messages", anthropic_body()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        state.ewma_tracker.get_latency("mocka").is_some(),
        "5xx failures still feed the latency tracker"
    );
}

/// `x-ccr-request-id` on success and errors plus `x-ccr-served-route` on
/// success across all three protocol surfaces.
#[tokio::test]
async fn correlation_headers_present_across_protocol_surfaces() {
    if skip_if_localhost_bind_unavailable("correlation_headers_present_across_surfaces") {
        return;
    }
    let (url, _) = spawn_fixed_upstream(200, json!({})).await;
    let (router, _state) = build_app(two_provider_config(&url, None, json!({"enabled": false})));

    let (status, headers, body) = send(&router, "/v1/messages", anthropic_body()).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(headers.contains_key("x-ccr-request-id"));
    assert_eq!(headers["x-ccr-served-route"], "mocka,test-model");

    let (status, headers, body) = send(&router, "/v1/chat/completions", chat_body()).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(headers.contains_key("x-ccr-request-id"));
    assert_eq!(headers["x-ccr-served-route"], "mocka,test-model");

    let (status, headers, body) = send(&router, "/v1/responses", responses_body()).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(headers.contains_key("x-ccr-request-id"));
    assert_eq!(headers["x-ccr-served-route"], "mocka,test-model");

    let (error_url, _) = spawn_fixed_upstream(500, json!({"error": {}})).await;
    let (router, _state) = build_app(two_provider_config(
        &error_url,
        None,
        json!({"enabled": false}),
    ));
    let (status, headers, _body) = send(&router, "/v1/messages", anthropic_body()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(headers.contains_key("x-ccr-request-id"));
}

/// A strict-model refusal is a client-visible API error: the requested model
/// was not served and no fallback is permitted, so the 503 body reports
/// `api_error` while a generic exhaustion stays `server_error`.
#[tokio::test]
async fn strict_model_exhaustion_reports_an_api_error_type() {
    if skip_if_localhost_bind_unavailable("strict_model_exhaustion_reports_an_api_error_type") {
        return;
    }
    let (url, hits) = spawn_fixed_upstream(500, json!({"error": {"message": "boom"}})).await;
    let config = json!({
        "Providers": [{
            "name": "mocka",
            "api_base_url": url,
            "api_key": "test-key",
            "models": ["test-model"]
        }],
        "Router": {
            "default": "mocka,test-model",
            "tiers": ["mocka,test-model"],
            "tierRetries": {"mocka": {"max_retries": 0}},
            "retrySweeps": {"enabled": false}
        },
        "API_TIMEOUT_MS": 5000
    });
    let (router, _state) = build_app(config);

    let mut body = anthropic_body();
    body["model"] = json!("strict:mocka,test-model");
    let (status, headers, payload) = send(&router, "/v1/messages", body).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {payload}");
    assert_eq!(payload["error"]["type"], "api_error");
    assert_eq!(payload["error"]["code"], "strict_model_unavailable");
    assert_eq!(headers["x-ccr-strict-model"], "true");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// A generic exhausted cascade keeps the `server_error` type.
#[tokio::test]
async fn generic_exhaustion_keeps_the_server_error_type() {
    if skip_if_localhost_bind_unavailable("generic_exhaustion_keeps_the_server_error_type") {
        return;
    }
    let (url, hits) = spawn_fixed_upstream(500, json!({"error": {"message": "boom"}})).await;
    let config = json!({
        "Providers": [{
            "name": "mocka",
            "api_base_url": url,
            "api_key": "test-key",
            "models": ["test-model"]
        }],
        "Router": {
            "default": "mocka,test-model",
            "tiers": ["mocka,test-model"],
            "tierRetries": {"mocka": {"max_retries": 0}},
            "retrySweeps": {"enabled": false}
        },
        "API_TIMEOUT_MS": 5000
    });
    let (router, _state) = build_app(config);

    let (status, _headers, payload) = send(&router, "/v1/messages", anthropic_body()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {payload}");
    assert_eq!(payload["error"]["type"], "server_error");
    assert_eq!(payload["error"]["code"], "service_unavailable");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}
