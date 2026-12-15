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
use support::{
    load_config, skip_if_localhost_bind_unavailable, spawn_fixed_upstream, spawn_upstream,
};
mod support;

fn build_app_with_breaker(
    config: ccr_rust::config::Config,
    circuit_breaker: Arc<CircuitBreaker>,
) -> Router {
    let state = ccr_rust::router::AppState::from_config(config)
        .unwrap()
        .with_circuit_breaker(circuit_breaker);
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
    // Transport-class openings are fail-open candidates; endpoint-auth
    // openings are deliberately excluded from fail-open fallback.
    for _ in 0..3 {
        cb.record_failure_at("tier1,m", CircuitFailureKind::ConnectionOrTransport, now);
        cb.record_failure_at(
            "tier0,m",
            CircuitFailureKind::ConnectionOrTransport,
            now + Duration::from_secs(5),
        );
    }
    assert_eq!(cb.state_snapshot("tier0,m"), CircuitStateKind::Open);
    assert_eq!(cb.state_snapshot("tier1,m"), CircuitStateKind::Open);

    let app = build_app_with_breaker(two_tier_config(&tier0_url, &tier1_url), cb.clone());
    let (status, body) = send_message(&app).await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(tier0_hits.load(Ordering::SeqCst), 0);
    assert_eq!(tier1_hits.load(Ordering::SeqCst), 1);
    assert_eq!(cb.state_snapshot("tier1,m"), CircuitStateKind::Closed);
}

#[tokio::test]
async fn embedded_context_window_error_in_200_cascades_without_tripping_circuit() {
    if skip_if_localhost_bind_unavailable(
        "embedded_context_window_error_in_200_cascades_without_tripping_circuit",
    ) {
        return;
    }
    let tier0_hits = Arc::new(AtomicUsize::new(0));
    let tier0_counter = tier0_hits.clone();
    let tier0_app = Router::new().route(
        "/chat/completions",
        post(move |axum::Json(payload): axum::Json<Value>| {
            let hits = tier0_counter.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let text = payload["messages"][0]["content"].as_str().unwrap_or("");
                if text.contains("OVERSIZED") {
                    axum::Json(json!({
                        "error": {
                            "code": "context_length_exceeded",
                            "message": "prompt is too long"
                        }
                    }))
                    .into_response()
                } else {
                    axum::Json(json!({
                        "id": "resp_t0",
                        "object": "chat.completion",
                        "created": 1,
                        "model": "m",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "from-t0"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                    }))
                    .into_response()
                }
            }
        }),
    );
    let l0 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr0 = l0.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l0, tier0_app).await;
    });
    let (tier1_url, tier1_hits) = spawn_fixed_upstream(200, json!({})).await;

    let cb = Arc::new(CircuitBreaker::new());
    let app = build_app_with_breaker(
        two_tier_config(&format!("http://{addr0}"), &tier1_url),
        cb.clone(),
    );

    for _ in 0..4 {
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
                            "messages": [{"role": "user", "content": "OVERSIZED prompt"}],
                            "max_tokens": 16
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    assert_eq!(tier0_hits.load(Ordering::SeqCst), 4);
    assert_eq!(tier1_hits.load(Ordering::SeqCst), 4);
    assert_eq!(cb.state_snapshot("tier0,m"), CircuitStateKind::Closed);

    let (status, body) = send_message(&app).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(tier0_hits.load(Ordering::SeqCst), 5);
    assert_eq!(tier1_hits.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn empty_200_sse_stream_does_not_close_half_open_circuit() {
    if skip_if_localhost_bind_unavailable("empty_200_sse_stream_does_not_close_half_open_circuit") {
        return;
    }
    let tier0_hits = Arc::new(AtomicUsize::new(0));
    let tier0_counter = tier0_hits.clone();
    let tier0_app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits = tier0_counter.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::empty())
                    .unwrap()
            }
        }),
    );
    let l0 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr0 = l0.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l0, tier0_app).await;
    });
    let (tier1_url, tier1_hits) = spawn_fixed_upstream(200, json!({})).await;

    let cb = Arc::new(CircuitBreaker::with_config(
        ccr_rust::circuit_breaker::CircuitBreakerConfig {
            failure_threshold: 1,
            base_cooldown: Duration::from_millis(20),
            max_cooldown: Duration::from_secs(10),
            immediate_open_on_endpoint_auth: true,
        },
    ));
    cb.record_failure_at(
        "tier0,m",
        CircuitFailureKind::EndpointAuthOrMissing,
        Instant::now() - Duration::from_secs(1),
    );
    let app = build_app_with_breaker(
        two_tier_config(&format!("http://{addr0}"), &tier1_url),
        cb.clone(),
    );

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "claude-sonnet-4-6",
                        "messages": [{"role": "user", "content": "hello"}],
                        "max_tokens": 16,
                        "stream": true
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(tier0_hits.load(Ordering::SeqCst), 1);
    assert_eq!(tier1_hits.load(Ordering::SeqCst), 1);
    assert_eq!(cb.state_snapshot("tier0,m"), CircuitStateKind::Open);
}

#[tokio::test]
async fn streaming_half_open_probe_stays_half_open_until_stream_ends() {
    if skip_if_localhost_bind_unavailable(
        "streaming_half_open_probe_stays_half_open_until_stream_ends",
    ) {
        return;
    }
    use futures::StreamExt;
    use tokio::sync::Notify;
    use tokio_stream::wrappers::ReceiverStream;

    let tail_gate = Arc::new(Notify::new());
    let gate_clone = tail_gate.clone();
    let tier0_hits = Arc::new(AtomicUsize::new(0));
    let tier0_counter = tier0_hits.clone();
    let tier0_app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits = tier0_counter.clone();
            let gate = gate_clone.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(4);
                tokio::spawn(async move {
                    let first = format!(
                        "data: {}\n\n",
                        json!({
                            "id": "chatcmpl-probe",
                            "object": "chat.completion.chunk",
                            "created": 1,
                            "model": "m",
                            "choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": null}]
                        })
                    );
                    let _ = tx.send(Ok(bytes::Bytes::from(first))).await;
                    gate.notified().await;
                    // Close without [DONE] -> truncated stream must re-open the HalfOpen probe.
                });
                axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(ReceiverStream::new(rx)))
                    .unwrap()
            }
        }),
    );
    let l0 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr0 = l0.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l0, tier0_app).await;
    });
    let (tier1_url, tier1_hits) = spawn_fixed_upstream(200, json!({})).await;

    let cb = Arc::new(CircuitBreaker::with_config(
        ccr_rust::circuit_breaker::CircuitBreakerConfig {
            failure_threshold: 1,
            base_cooldown: Duration::from_secs(15),
            max_cooldown: Duration::from_secs(60),
            immediate_open_on_endpoint_auth: true,
        },
    ));
    cb.record_failure_at(
        "tier0,m",
        CircuitFailureKind::EndpointAuthOrMissing,
        Instant::now() - Duration::from_secs(20),
    );
    let app = build_app_with_breaker(
        two_tier_config(&format!("http://{addr0}"), &tier1_url),
        cb.clone(),
    );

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
                        "messages": [{"role": "user", "content": "probe"}],
                        "max_tokens": 16,
                        "stream": true
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut stream = resp.into_body().into_data_stream();
    let _first = stream.next().await.unwrap().unwrap();
    // While the probe stream is still open, circuit must stay HalfOpen and a second request must skip tier0.
    assert_eq!(cb.state_snapshot("tier0,m"), CircuitStateKind::HalfOpen);
    let (s2, _) = send_message(&app).await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(tier0_hits.load(Ordering::SeqCst), 1);
    assert_eq!(tier1_hits.load(Ordering::SeqCst), 1);

    // Release stream without [DONE] -> truncated stream re-opens tier0.
    tail_gate.notify_one();
    while stream.next().await.is_some() {}
    tokio::time::timeout(Duration::from_secs(2), async {
        while cb.state_snapshot("tier0,m") != CircuitStateKind::Open {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("truncated probe stream must re-open circuit");
}

#[tokio::test]
async fn mid_cascade_trip_falls_back_to_remaining_open_route() {
    if skip_if_localhost_bind_unavailable("mid_cascade_trip_falls_back_to_remaining_open_route") {
        return;
    }
    let (tier0_url, tier0_hits) =
        spawn_fixed_upstream(401, json!({"error": {"message": "bad key"}})).await;
    let (tier1_url, tier1_hits) = spawn_fixed_upstream(200, json!({})).await;
    let cb = Arc::new(CircuitBreaker::new());
    for _ in 0..3 {
        cb.record_failure_at(
            "tier1,m",
            CircuitFailureKind::ConnectionOrTransport,
            Instant::now(),
        );
    }
    let app = build_app_with_breaker(two_tier_config(&tier0_url, &tier1_url), cb.clone());

    let (status, body) = send_message(&app).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(tier0_hits.load(Ordering::SeqCst), 1);
    assert_eq!(tier1_hits.load(Ordering::SeqCst), 1);
    assert_eq!(cb.state_snapshot("tier0,m"), CircuitStateKind::Open);
    assert_eq!(cb.state_snapshot("tier1,m"), CircuitStateKind::Closed);
}

#[tokio::test]
async fn same_tier_retries_stop_immediately_when_circuit_opens() {
    if skip_if_localhost_bind_unavailable("same_tier_retries_stop_immediately_when_circuit_opens") {
        return;
    }
    let (tier0_url, tier0_hits) =
        spawn_fixed_upstream(503, json!({"error": {"message": "down"}})).await;
    let (tier1_url, tier1_hits) = spawn_fixed_upstream(200, json!({})).await;
    let cfg = load_config(&json!({
        "Providers": [
            {"name": "tier0", "api_base_url": tier0_url, "api_key": "k0", "models": ["m"]},
            {"name": "tier1", "api_base_url": tier1_url, "api_key": "k1", "models": ["m"]}
        ],
        "Router": {
            "default": "tier0,m",
            "tiers": ["tier0,m", "tier1,m"],
            "strictTierOrder": true,
            "tierRetries": {
                "tier0": {"max_retries": 5, "base_backoff_ms": 1, "max_backoff_ms": 1},
                "tier1": {"max_retries": 0}
            }
        },
        "API_TIMEOUT_MS": 5000
    }));
    let cb = Arc::new(CircuitBreaker::new());
    let app = build_app_with_breaker(cfg, cb.clone());

    let (status, body) = send_message(&app).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    // Default failure_threshold is 3: stops at 3 attempts instead of 6.
    assert_eq!(tier0_hits.load(Ordering::SeqCst), 3);
    assert_eq!(tier1_hits.load(Ordering::SeqCst), 1);
    assert_eq!(cb.state_snapshot("tier0,m"), CircuitStateKind::Open);
}

#[tokio::test]
async fn hedge_skips_occupied_half_open_probe_on_next_tier() {
    if skip_if_localhost_bind_unavailable("hedge_skips_occupied_half_open_probe_on_next_tier") {
        return;
    }
    let tier0_hits = Arc::new(AtomicUsize::new(0));
    let tier0_counter = tier0_hits.clone();
    let tier0_app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits = tier0_counter.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                axum::Json(json!({
                    "id": "resp_slow_ok",
                    "object": "chat.completion",
                    "created": 1,
                    "model": "m",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                }))
                .into_response()
            }
        }),
    );
    let l0 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr0 = l0.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l0, tier0_app).await;
    });
    let (tier1_url, tier1_hits) = spawn_fixed_upstream(200, json!({})).await;

    let cfg = load_config(&json!({
        "Providers": [
            {"name": "tier0", "api_base_url": format!("http://{addr0}"), "api_key": "k0", "models": ["m"]},
            {"name": "tier1", "api_base_url": tier1_url, "api_key": "k1", "models": ["m"]}
        ],
        "Router": {
            "default": "tier0,m",
            "tiers": ["tier0,m", "tier1,m"],
            "strictTierOrder": true,
            "hedging": {"enabled": true, "ttftThresholdMs": 10},
            "tierRetries": {
                "tier0": {"max_retries": 0},
                "tier1": {"max_retries": 0}
            }
        },
        "API_TIMEOUT_MS": 5000
    }));
    let cb = Arc::new(CircuitBreaker::new());
    cb.record_failure_at(
        "tier1,m",
        CircuitFailureKind::EndpointAuthOrMissing,
        Instant::now() - Duration::from_secs(20),
    );
    // Occupy tier1's single HalfOpen probe slot.
    let _occupied_probe = cb.acquire_attempt("tier1,m").unwrap();
    let app = build_app_with_breaker(cfg, cb.clone());

    let (status, body) = send_message(&app).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(tier0_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        tier1_hits.load(Ordering::SeqCst),
        0,
        "hedge must not launch into an occupied HalfOpen probe"
    );
}

/// A single HTTP 408 is a timeout-class failure: it counts toward the default
/// failure threshold but must not open the circuit immediately, so a retry on
/// the same tier still reaches a now-healthy upstream.
#[tokio::test]
async fn http_408_counts_toward_threshold_without_opening_circuit() {
    if skip_if_localhost_bind_unavailable(
        "http_408_counts_toward_threshold_without_opening_circuit",
    ) {
        return;
    }
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits = counter.clone();
            async move {
                let n = hits.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    (
                        StatusCode::REQUEST_TIMEOUT,
                        axum::Json(json!({"error": {"message": "request timeout"}})),
                    )
                        .into_response()
                } else {
                    axum::Json(json!({
                        "id": "resp_ok",
                        "object": "chat.completion",
                        "created": 1,
                        "model": "m",
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": "ok"},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                    }))
                    .into_response()
                }
            }
        }),
    );
    let upstream_url = spawn_upstream(app).await;
    let config = load_config(&json!({
        "Providers": [
            {"name": "tier0", "api_base_url": upstream_url, "api_key": "k0", "models": ["m"]}
        ],
        "Router": {
            "default": "tier0,m",
            "tiers": ["tier0,m"],
            "tierRetries": {"tier0": {"max_retries": 0}}
        },
        "API_TIMEOUT_MS": 5000
    }));
    let cb = Arc::new(CircuitBreaker::new());
    let app = build_app_with_breaker(config, cb.clone());

    let (first_status, first_body) = send_message(&app).await;
    assert_ne!(first_status, StatusCode::OK, "body: {first_body}");
    assert_eq!(
        cb.state_snapshot("tier0,m"),
        CircuitStateKind::Closed,
        "one 408 must not open the circuit"
    );

    let (second_status, second_body) = send_message(&app).await;
    assert_eq!(second_status, StatusCode::OK, "body: {second_body}");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        cb.state_snapshot("tier0,m"),
        CircuitStateKind::Closed,
        "a successful retry on the same tier keeps the circuit closed"
    );
}
