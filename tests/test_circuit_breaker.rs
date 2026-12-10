// SPDX-License-Identifier: AGPL-3.0-or-later
//! Integration tests for per-route `CircuitBreaker` wiring in the router and dispatch.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower::ServiceExt;

use ccr_rust::circuit_breaker::{CircuitBreaker, CircuitFailureKind, CircuitStateKind};

fn skip_if_localhost_bind_unavailable(test_name: &str) -> bool {
    if std::net::TcpListener::bind("127.0.0.1:0").is_ok() {
        return false;
    }
    eprintln!("Skipping {test_name}: cannot bind localhost sockets in this environment");
    true
}

async fn spawn_fixed_upstream(status: u16, body: Value) -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let status = StatusCode::from_u16(status).expect("valid status code");
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits = counter.clone();
            let body = body.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                if status.is_success() {
                    axum::Json(json!({
                        "id": "resp_ok",
                        "object": "chat.completion",
                        "created": 1,
                        "model": "test-model",
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": "ok"},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                    }))
                    .into_response()
                } else {
                    (status, axum::Json(body)).into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), hits)
}

fn load_config(config_json: &Value) -> ccr_rust::config::Config {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(&path, serde_json::to_vec(config_json).unwrap()).unwrap();
    ccr_rust::config::Config::from_file(path.to_str().unwrap()).unwrap()
}

fn build_app_with_breaker(
    config: ccr_rust::config::Config,
    circuit_breaker: Arc<CircuitBreaker>,
) -> Router {
    let state = ccr_rust::router::AppState {
        config,
        ewma_tracker: Arc::new(ccr_rust::routing::EwmaTracker::new()),
        gp_router: None,
        transformer_registry: Arc::new(ccr_rust::transformer::TransformerRegistry::new()),
        active_streams: Arc::new(AtomicUsize::new(0)),
        max_streams: 0,
        ratelimit_tracker: Arc::new(ccr_rust::ratelimit::RateLimitTracker::new()),
        circuit_breaker,
        admission_tracker: Arc::new(ccr_rust::admission::AdmissionTracker::new()),
        retry_budget: Arc::new(ccr_rust::retry_budget::RetryBudget::new()),
        sticky_sessions: Arc::new(ccr_rust::stickiness::StickySessionTracker::new(
            Duration::from_secs(3600),
        )),
        thought_signatures: Arc::new(ccr_rust::router::ThoughtSignatureCache::new()),
        quota_tracker: Arc::new(ccr_rust::quota::QuotaTracker::new()),
        shutdown_timeout: 30,
        debug_capture: None,
    };
    Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .with_state(state)
}

async fn send_message(app: &Router) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "claude-sonnet-4-6",
                        "messages": [{"role": "user", "content": "hello"}],
                        "max_tokens": 16
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn two_tier_config(tier0_url: &str, tier1_url: &str) -> ccr_rust::config::Config {
    load_config(&json!({
        "Providers": [
            {"name": "tier0", "api_base_url": tier0_url, "api_key": "k0", "models": ["m"]},
            {"name": "tier1", "api_base_url": tier1_url, "api_key": "k1", "models": ["m"]}
        ],
        "Router": {
            "default": "tier0,m",
            "tiers": ["tier0,m", "tier1,m"],
            "strictTierOrder": true,
            "tierRetries": {
                "tier0": {"max_retries": 0},
                "tier1": {"max_retries": 0}
            }
        },
        "API_TIMEOUT_MS": 5000
    }))
}

#[tokio::test]
async fn circuit_breaker_skips_open_tier_and_routes_directly_to_healthy_tier() {
    if skip_if_localhost_bind_unavailable(
        "circuit_breaker_skips_open_tier_and_routes_directly_to_healthy_tier",
    ) {
        return;
    }
    let (tier0_url, tier0_hits) =
        spawn_fixed_upstream(503, json!({"error": {"message": "unavailable"}})).await;
    let (tier1_url, tier1_hits) = spawn_fixed_upstream(200, json!({})).await;
    let cb = Arc::new(CircuitBreaker::new());
    let app = build_app_with_breaker(two_tier_config(&tier0_url, &tier1_url), cb.clone());

    for _ in 0..3 {
        let (status, body) = send_message(&app).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
    }
    assert_eq!(tier0_hits.load(Ordering::SeqCst), 3);
    assert_eq!(tier1_hits.load(Ordering::SeqCst), 3);
    assert_eq!(cb.state_snapshot("tier0,m"), CircuitStateKind::Open);
    assert_eq!(cb.state_snapshot("tier1,m"), CircuitStateKind::Closed);

    // Next request must skip tier0 completely and succeed directly on tier1.
    let (status, body) = send_message(&app).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(
        tier0_hits.load(Ordering::SeqCst),
        3,
        "open tier0 must receive 0 extra hits once tripped"
    );
    assert_eq!(tier1_hits.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn client_400_bad_request_never_opens_circuit_breaker() {
    if skip_if_localhost_bind_unavailable("client_400_bad_request_never_opens_circuit_breaker") {
        return;
    }
    let (tier0_url, tier0_hits) =
        spawn_fixed_upstream(400, json!({"error": {"message": "invalid payload"}})).await;
    let (tier1_url, tier1_hits) = spawn_fixed_upstream(200, json!({})).await;
    let cb = Arc::new(CircuitBreaker::new());
    let app = build_app_with_breaker(two_tier_config(&tier0_url, &tier1_url), cb.clone());

    for _ in 0..5 {
        let (status, body) = send_message(&app).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
    }
    assert_eq!(tier0_hits.load(Ordering::SeqCst), 5);
    assert_eq!(tier1_hits.load(Ordering::SeqCst), 5);
    assert_eq!(cb.state_snapshot("tier0,m"), CircuitStateKind::Closed);
}

#[tokio::test]
async fn all_open_routes_fail_open_to_shortest_cooldown_route() {
    if skip_if_localhost_bind_unavailable("all_open_routes_fail_open_to_shortest_cooldown_route") {
        return;
    }
    let (tier0_url, tier0_hits) =
        spawn_fixed_upstream(503, json!({"error": {"message": "still down"}})).await;
    let (tier1_url, tier1_hits) = spawn_fixed_upstream(200, json!({})).await;
    let cb = Arc::new(CircuitBreaker::new());
    let now = Instant::now();
    // Open tier1 earlier so its remaining cooldown is shorter than tier0's.
    cb.record_failure_at("tier1,m", CircuitFailureKind::EndpointAuthOrMissing, now);
    cb.record_failure_at(
        "tier0,m",
        CircuitFailureKind::EndpointAuthOrMissing,
        now + Duration::from_secs(5),
    );
    assert_eq!(cb.state_snapshot("tier0,m"), CircuitStateKind::Open);
    assert_eq!(cb.state_snapshot("tier1,m"), CircuitStateKind::Open);

    let app = build_app_with_breaker(two_tier_config(&tier0_url, &tier1_url), cb.clone());
    let (status, body) = send_message(&app).await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(tier0_hits.load(Ordering::SeqCst), 0);
    assert_eq!(tier1_hits.load(Ordering::SeqCst), 1);
    assert_eq!(cb.state_snapshot("tier1,m"), CircuitStateKind::Closed);
}
