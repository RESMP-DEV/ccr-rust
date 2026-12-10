// SPDX-License-Identifier: AGPL-3.0-or-later
//! End-to-end integration tests for context-gated and quota-reserve-gated
//! tier selection (`Router.quotaSources` + `Router.tierGates`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tower::ServiceExt;

fn skip_if_localhost_bind_unavailable(test_name: &str) -> bool {
    if std::net::TcpListener::bind("127.0.0.1:0").is_ok() {
        return false;
    }
    eprintln!("Skipping {test_name}: cannot bind localhost sockets in this environment");
    true
}

async fn spawn_zai_429_upstream() -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits = counter.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error": {"message": "rate limited"}})),
                )
                    .into_response()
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

/// A healthy Z.AI upstream: without `promoteToFront` it would serve the
/// default-primary alias, which is exactly what promotion must preempt.
async fn spawn_zai_ok_upstream() -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits = counter.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "id": "resp_zai",
                    "object": "chat.completion",
                    "created": 1,
                    "model": "glm-5.4",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "ZAI_SERVED"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                }))
                .into_response()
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

#[derive(Clone)]
struct MinimaxMockState {
    m4_hits: Arc<AtomicUsize>,
    m31_hits: Arc<AtomicUsize>,
}

async fn spawn_minimax_upstream() -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let m4_hits = Arc::new(AtomicUsize::new(0));
    let m31_hits = Arc::new(AtomicUsize::new(0));
    let state = MinimaxMockState {
        m4_hits: m4_hits.clone(),
        m31_hits: m31_hits.clone(),
    };

    async fn handle(State(state): State<MinimaxMockState>, body: Json<Value>) -> impl IntoResponse {
        let model = body
            .0
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let marker = if model == "MiniMax-M4" {
            state.m4_hits.fetch_add(1, Ordering::SeqCst);
            "M4_SERVED"
        } else if model == "MiniMax-M3.1-Flash" {
            state.m31_hits.fetch_add(1, Ordering::SeqCst);
            "M31_SERVED"
        } else {
            "UNKNOWN_MODEL"
        };

        Json(json!({
            "id": "resp_minimax",
            "object": "chat.completion",
            "created": 1,
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": marker},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        }))
    }

    let app = Router::new()
        .route("/chat/completions", post(handle))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), m4_hits, m31_hits)
}

#[derive(Clone)]
struct QuotaMockState {
    hits: Arc<AtomicUsize>,
    auth_headers: Arc<Mutex<Vec<String>>>,
    status: StatusCode,
    payload: Value,
}

async fn spawn_remains_percent_server(
    status: StatusCode,
    payload: Value,
) -> (String, Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let auth_headers = Arc::new(Mutex::new(Vec::new()));
    let state = QuotaMockState {
        hits: hits.clone(),
        auth_headers: auth_headers.clone(),
        status,
        payload,
    };

    async fn handle(State(state): State<QuotaMockState>, headers: HeaderMap) -> impl IntoResponse {
        state.hits.fetch_add(1, Ordering::SeqCst);
        if let Some(auth) = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        {
            state.auth_headers.lock().unwrap().push(auth.to_string());
        }
        (state.status, Json(state.payload.clone())).into_response()
    }

    let app = Router::new()
        .route("/remains_percent", get(handle))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/remains_percent"), hits, auth_headers)
}

fn load_config(zai_url: &str, minimax_url: &str, quota_url: &str) -> ccr_rust::config::Config {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let config_json = json!({
        "Providers": [
            {
                "name": "zai",
                "api_base_url": zai_url,
                "api_key": "zai-key",
                "models": ["glm-5.4"]
            },
            {
                "name": "minimax",
                "api_base_url": minimax_url,
                "api_key": "minimax-key",
                "models": ["MiniMax-M4", "MiniMax-M3.1-Flash"]
            }
        ],
        "Router": {
            "default": "zai,glm-5.4",
            "strictTierOrder": true,
            "tiers": [
                "zai,glm-5.4",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash"
            ],
            "quotaSources": {
                "minimax_plan": {
                    "kind": "minimax_remains_percent",
                    "url": quota_url,
                    "apiKey": "minimax-quota-key",
                    "pollIntervalMs": 50,
                    "staleAfterMs": 5000,
                    "requestTimeoutMs": 1000
                }
            },
            "tierGates": {
                "minimax,MiniMax-M4": {
                    "maxPromptTokens": 200,
                    "quotaSource": "minimax_plan",
                    "minIntervalRemainingPct": 50.0,
                    "bypassOnDirect": true,
                    "bypassOnStrict": true,
                    "promoteToFront": true
                }
            }
        },
        "API_TIMEOUT_MS": 5000
    });
    std::fs::write(&path, serde_json::to_vec(&config_json).unwrap()).unwrap();
    ccr_rust::config::Config::from_file(path.to_str().unwrap()).expect("valid test config")
}

fn build_app_with_pollers(
    config: ccr_rust::config::Config,
) -> (Router, Arc<ccr_rust::quota::QuotaTracker>) {
    let quota_tracker = Arc::new(ccr_rust::quota::QuotaTracker::new());
    let state = ccr_rust::router::AppState {
        config,
        ewma_tracker: Arc::new(ccr_rust::routing::EwmaTracker::new()),
        gp_router: None,
        transformer_registry: Arc::new(ccr_rust::transformer::TransformerRegistry::new()),
        active_streams: Arc::new(AtomicUsize::new(0)),
        max_streams: 0,
        ratelimit_tracker: Arc::new(ccr_rust::ratelimit::RateLimitTracker::new()),
        circuit_breaker: Arc::new(ccr_rust::circuit_breaker::CircuitBreaker::new()),
        admission_tracker: Arc::new(ccr_rust::admission::AdmissionTracker::new()),
        retry_budget: Arc::new(ccr_rust::retry_budget::RetryBudget::new()),
        sticky_sessions: Arc::new(ccr_rust::stickiness::StickySessionTracker::new(
            Duration::from_secs(3600),
        )),
        thought_signatures: Arc::new(ccr_rust::router::ThoughtSignatureCache::new()),
        quota_tracker: quota_tracker.clone(),
        shutdown_timeout: 30,
        debug_capture: None,
    };
    ccr_rust::quota::spawn_quota_pollers(&state.config, state.quota_tracker.clone());
    let app = Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .with_state(state);
    (app, quota_tracker)
}

async fn wait_for_snapshot(tracker: &ccr_rust::quota::QuotaTracker, source: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if tracker
            .snapshot_if_fresh(source, Duration::from_secs(5))
            .is_some()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for quota snapshot for '{source}'");
}

async fn wait_for_poll_hits(hits: &AtomicUsize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if hits.load(Ordering::SeqCst) > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for quota poller request");
}

async fn send_message(app: &Router, model: &str, content: &str) -> (StatusCode, Value) {
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": content}],
        "max_tokens": 64
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"raw_body": String::from_utf8_lossy(&bytes).to_string()}));
    (status, value)
}

fn response_text(body: &Value) -> &str {
    body.get("content")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|block| block.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

#[tokio::test]
async fn short_prompt_with_healthy_headroom_routes_to_minimax_m4() {
    if skip_if_localhost_bind_unavailable("short_prompt_with_healthy_headroom_routes_to_minimax_m4")
    {
        return;
    }
    let (zai_url, _zai_hits) = spawn_zai_429_upstream().await;
    let (minimax_url, m4_hits, m31_hits) = spawn_minimax_upstream().await;
    let (quota_url, _poll_hits, auth_headers) = spawn_remains_percent_server(
        StatusCode::OK,
        json!({
            "base_resp": {"status_code": 0},
            "model_remains": [{
                "model_name": "MiniMax-M4",
                "current_interval_remaining_percent": 80.0,
                "current_weekly_remaining_percent": 90.0
            }]
        }),
    )
    .await;

    let config = load_config(&zai_url, &minimax_url, &quota_url);
    let (app, tracker) = build_app_with_pollers(config);
    wait_for_snapshot(&tracker, "minimax_plan").await;

    let (status, body) = send_message(&app, "claude-sonnet-4-6", "short prompt").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M4_SERVED");
    assert_eq!(m4_hits.load(Ordering::SeqCst), 1);
    assert_eq!(m31_hits.load(Ordering::SeqCst), 0);
    assert!(
        auth_headers
            .lock()
            .unwrap()
            .iter()
            .any(|h| h == "Bearer minimax-quota-key"),
        "quota poller must send Bearer auth header"
    );
}

#[tokio::test]
async fn long_prompt_with_healthy_headroom_skips_m4_and_hits_m31() {
    if skip_if_localhost_bind_unavailable("long_prompt_with_healthy_headroom_skips_m4_and_hits_m31")
    {
        return;
    }
    let (zai_url, _zai_hits) = spawn_zai_429_upstream().await;
    let (minimax_url, m4_hits, m31_hits) = spawn_minimax_upstream().await;
    let (quota_url, _poll_hits, _auth_headers) = spawn_remains_percent_server(
        StatusCode::OK,
        json!({
            "base_resp": {"status_code": 0},
            "model_remains": [{
                "model_name": "MiniMax-M4",
                "current_interval_remaining_percent": 80.0,
                "current_weekly_remaining_percent": 90.0
            }]
        }),
    )
    .await;

    let config = load_config(&zai_url, &minimax_url, &quota_url);
    let (app, tracker) = build_app_with_pollers(config);
    wait_for_snapshot(&tracker, "minimax_plan").await;

    let long_prompt = "token ".repeat(600);
    let (status, body) = send_message(&app, "claude-sonnet-4-6", &long_prompt).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M31_SERVED");
    assert_eq!(m4_hits.load(Ordering::SeqCst), 0);
    assert_eq!(m31_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn short_prompt_with_low_headroom_skips_m4_and_hits_m31() {
    if skip_if_localhost_bind_unavailable("short_prompt_with_low_headroom_skips_m4_and_hits_m31") {
        return;
    }
    let (zai_url, _zai_hits) = spawn_zai_429_upstream().await;
    let (minimax_url, m4_hits, m31_hits) = spawn_minimax_upstream().await;
    let (quota_url, _poll_hits, _auth_headers) = spawn_remains_percent_server(
        StatusCode::OK,
        json!({
            "base_resp": {"status_code": 0},
            "model_remains": [{
                "model_name": "MiniMax-M4",
                "current_interval_used_percent": 70.0,
                "current_weekly_remaining_percent": 90.0
            }]
        }),
    )
    .await;

    let config = load_config(&zai_url, &minimax_url, &quota_url);
    let (app, tracker) = build_app_with_pollers(config);
    wait_for_snapshot(&tracker, "minimax_plan").await;

    let (status, body) = send_message(&app, "claude-sonnet-4-6", "short prompt").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M31_SERVED");
    assert_eq!(m4_hits.load(Ordering::SeqCst), 0);
    assert_eq!(m31_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn low_headroom_with_strict_pin_bypasses_gate_and_hits_m4() {
    if skip_if_localhost_bind_unavailable("low_headroom_with_strict_pin_bypasses_gate_and_hits_m4")
    {
        return;
    }
    let (zai_url, _zai_hits) = spawn_zai_429_upstream().await;
    let (minimax_url, m4_hits, m31_hits) = spawn_minimax_upstream().await;
    let (quota_url, _poll_hits, _auth_headers) = spawn_remains_percent_server(
        StatusCode::OK,
        json!({
            "base_resp": {"status_code": 0},
            "model_remains": [{
                "model_name": "MiniMax-M4",
                "current_interval_remaining_percent": 30.0,
                "current_weekly_remaining_percent": 90.0
            }]
        }),
    )
    .await;

    let config = load_config(&zai_url, &minimax_url, &quota_url);
    let (app, tracker) = build_app_with_pollers(config);
    wait_for_snapshot(&tracker, "minimax_plan").await;

    let (status, body) = send_message(&app, "strict:minimax,MiniMax-M4", "short prompt").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M4_SERVED");
    assert_eq!(m4_hits.load(Ordering::SeqCst), 1);
    assert_eq!(m31_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn quota_server_500_fails_open_and_routes_to_m4() {
    if skip_if_localhost_bind_unavailable("quota_server_500_fails_open_and_routes_to_m4") {
        return;
    }
    let (zai_url, _zai_hits) = spawn_zai_429_upstream().await;
    let (minimax_url, m4_hits, m31_hits) = spawn_minimax_upstream().await;
    let (quota_url, poll_hits, _auth_headers) = spawn_remains_percent_server(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"error": "upstream unavailable"}),
    )
    .await;

    let config = load_config(&zai_url, &minimax_url, &quota_url);
    let (app, _tracker) = build_app_with_pollers(config);
    wait_for_poll_hits(&poll_hits).await;

    let (status, body) = send_message(&app, "claude-sonnet-4-6", "short prompt").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M4_SERVED");
    assert_eq!(m4_hits.load(Ordering::SeqCst), 1);
    assert_eq!(m31_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn promote_to_front_moves_m4_ahead_of_healthy_zai() {
    if skip_if_localhost_bind_unavailable("promote_to_front_moves_m4_ahead_of_healthy_zai") {
        return;
    }
    let (zai_url, zai_hits) = spawn_zai_ok_upstream().await;
    let (minimax_url, m4_hits, m31_hits) = spawn_minimax_upstream().await;
    let (quota_url, _poll_hits, _auth_headers) = spawn_remains_percent_server(
        StatusCode::OK,
        json!({
            "base_resp": {"status_code": 0},
            "model_remains": [{
                "model_name": "MiniMax-M4",
                "current_interval_remaining_percent": 80.0,
                "current_weekly_remaining_percent": 90.0
            }]
        }),
    )
    .await;

    let config = load_config(&zai_url, &minimax_url, &quota_url);
    let (app, tracker) = build_app_with_pollers(config);
    wait_for_snapshot(&tracker, "minimax_plan").await;

    let (status, body) = send_message(&app, "claude-sonnet-4-6", "short prompt").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M4_SERVED");
    assert_eq!(
        zai_hits.load(Ordering::SeqCst),
        0,
        "promotion must preempt a healthy default-primary tier"
    );
    assert_eq!(m4_hits.load(Ordering::SeqCst), 1);
    assert_eq!(m31_hits.load(Ordering::SeqCst), 0);
}
