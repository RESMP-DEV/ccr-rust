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
    load_config_with_gate(
        zai_url,
        minimax_url,
        quota_url,
        json!({
            "maxPromptTokens": 200,
            "quotaSource": "minimax_plan",
            "minIntervalRemainingPct": 50.0,
            "bypassOnDirect": true,
            "bypassOnStrict": true,
            "promoteToFront": true
        }),
    )
}

fn load_config_with_gate(
    zai_url: &str,
    minimax_url: &str,
    quota_url: &str,
    m4_gate: Value,
) -> ccr_rust::config::Config {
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
                "minimax,MiniMax-M4": m4_gate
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
    let state = ccr_rust::router::AppState::from_config(config)
        .unwrap()
        .with_quota_tracker(quota_tracker.clone());
    ccr_rust::quota::spawn_quota_pollers(
        &state.policy_snapshot().config,
        state.quota_tracker.clone(),
    );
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

#[tokio::test]
async fn rollover_taper_e2e_gates_far_from_reset_and_admits_near_reset() {
    if skip_if_localhost_bind_unavailable(
        "rollover_taper_e2e_gates_far_from_reset_and_admits_near_reset",
    ) {
        return;
    }
    let gate = json!({
        "quotaSource": "minimax_plan",
        "minIntervalRemainingPct": 50.0,
        "intervalResetTaperWindowMs": 5_400_000,
        "minIntervalRemainingPctAtReset": 10.0,
        "promoteToFront": false
    });

    // 3h before reset: 35% < 50% -> M4 gated out, M3.1-Flash serves.
    let (zai_url, _) = spawn_zai_429_upstream().await;
    let (minimax_url, m4_hits_far, m31_hits_far) = spawn_minimax_upstream().await;
    let (quota_url_far, _, _) = spawn_remains_percent_server(
        StatusCode::OK,
        json!({
            "base_resp": {"status_code": 0},
            "model_remains": [{
                "model_name": "general",
                "current_interval_used_percent": 65.0,
                "current_weekly_used_percent": 20.0,
                "remains_time": 10_800_000
            }]
        }),
    )
    .await;
    let (app_far, tracker_far) = build_app_with_pollers(load_config_with_gate(
        &zai_url,
        &minimax_url,
        &quota_url_far,
        gate.clone(),
    ));
    wait_for_snapshot(&tracker_far, "minimax_plan").await;

    let (status, body) = send_message(&app_far, "claude-sonnet-4-6", "short prompt").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M31_SERVED");
    assert_eq!(m4_hits_far.load(Ordering::SeqCst), 0);
    assert_eq!(m31_hits_far.load(Ordering::SeqCst), 1);

    // 20m before reset (inside 90m taper window): floor ≈ 18.89% -> 35% allowed, M4 serves.
    let (zai_url_near, _) = spawn_zai_429_upstream().await;
    let (minimax_url_near, m4_hits_near, m31_hits_near) = spawn_minimax_upstream().await;
    let (quota_url_near, _, _) = spawn_remains_percent_server(
        StatusCode::OK,
        json!({
            "base_resp": {"status_code": 0},
            "model_remains": [{
                "model_name": "general",
                "current_interval_used_percent": 65.0,
                "current_weekly_used_percent": 20.0,
                "remains_time": 1_200_000
            }]
        }),
    )
    .await;
    let (app_near, tracker_near) = build_app_with_pollers(load_config_with_gate(
        &zai_url_near,
        &minimax_url_near,
        &quota_url_near,
        gate,
    ));
    wait_for_snapshot(&tracker_near, "minimax_plan").await;

    let (status, body) = send_message(&app_near, "claude-sonnet-4-6", "short prompt").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M4_SERVED");
    assert_eq!(m4_hits_near.load(Ordering::SeqCst), 1);
    assert_eq!(m31_hits_near.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn split_promote_vs_fallback_e2e_routes_across_all_three_bands() {
    if skip_if_localhost_bind_unavailable(
        "split_promote_vs_fallback_e2e_routes_across_all_three_bands",
    ) {
        return;
    }
    let gate = json!({
        "quotaSource": "minimax_plan",
        "minIntervalRemainingPct": 20.0,
        "promoteMinIntervalRemainingPct": 60.0,
        "promoteToFront": true
    });

    // Band 1 (65%): promotes M4 ahead of healthy Z.AI.
    let (zai_url, zai_hits) = spawn_zai_ok_upstream().await;
    let (minimax_url, m4_hits, _) = spawn_minimax_upstream().await;
    let (quota_url, _, _) = spawn_remains_percent_server(
        StatusCode::OK,
        json!({
            "base_resp": {"status_code": 0},
            "model_remains": [{
                "model_name": "general",
                "current_interval_remaining_percent": 65.0,
                "current_weekly_remaining_percent": 90.0
            }]
        }),
    )
    .await;
    let (app, tracker) = build_app_with_pollers(load_config_with_gate(
        &zai_url,
        &minimax_url,
        &quota_url,
        gate.clone(),
    ));
    wait_for_snapshot(&tracker, "minimax_plan").await;
    let (status, body) = send_message(&app, "claude-sonnet-4-6", "short prompt").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M4_SERVED");
    assert_eq!(zai_hits.load(Ordering::SeqCst), 0);
    assert_eq!(m4_hits.load(Ordering::SeqCst), 1);

    // Band 2a (35% + healthy Z.AI): does NOT promote ahead of Z.AI.
    let (zai_url2, zai_hits2) = spawn_zai_ok_upstream().await;
    let (minimax_url2, m4_hits2, _) = spawn_minimax_upstream().await;
    let (quota_url2, _, _) = spawn_remains_percent_server(
        StatusCode::OK,
        json!({
            "base_resp": {"status_code": 0},
            "model_remains": [{
                "model_name": "general",
                "current_interval_remaining_percent": 35.0,
                "current_weekly_remaining_percent": 90.0
            }]
        }),
    )
    .await;
    let (app2, tracker2) = build_app_with_pollers(load_config_with_gate(
        &zai_url2,
        &minimax_url2,
        &quota_url2,
        gate.clone(),
    ));
    wait_for_snapshot(&tracker2, "minimax_plan").await;
    let (status, body) = send_message(&app2, "claude-sonnet-4-6", "short prompt").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "ZAI_SERVED");
    assert_eq!(zai_hits2.load(Ordering::SeqCst), 1);
    assert_eq!(m4_hits2.load(Ordering::SeqCst), 0);

    // Band 2b (35% + Z.AI 429): M4 remains eligible as fallback behind Z.AI and serves!
    let (zai_429_url, zai_429_hits) = spawn_zai_429_upstream().await;
    let (minimax_url3, m4_hits3, m31_hits3) = spawn_minimax_upstream().await;
    let (app3, tracker3) = build_app_with_pollers(load_config_with_gate(
        &zai_429_url,
        &minimax_url3,
        &quota_url2,
        gate.clone(),
    ));
    wait_for_snapshot(&tracker3, "minimax_plan").await;
    let (status, body) = send_message(&app3, "claude-sonnet-4-6", "short prompt").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M4_SERVED");
    assert_eq!(zai_429_hits.load(Ordering::SeqCst), 1);
    assert_eq!(m4_hits3.load(Ordering::SeqCst), 1);
    assert_eq!(m31_hits3.load(Ordering::SeqCst), 0);

    // Band 3 (10% + Z.AI 429): M4 is gated out completely -> M3.1-Flash serves.
    let (zai_429_url4, _) = spawn_zai_429_upstream().await;
    let (minimax_url4, m4_hits4, m31_hits4) = spawn_minimax_upstream().await;
    let (quota_url4, _, _) = spawn_remains_percent_server(
        StatusCode::OK,
        json!({
            "base_resp": {"status_code": 0},
            "model_remains": [{
                "model_name": "general",
                "current_interval_remaining_percent": 10.0,
                "current_weekly_remaining_percent": 90.0
            }]
        }),
    )
    .await;
    let (app4, tracker4) = build_app_with_pollers(load_config_with_gate(
        &zai_429_url4,
        &minimax_url4,
        &quota_url4,
        gate,
    ));
    wait_for_snapshot(&tracker4, "minimax_plan").await;
    let (status, body) = send_message(&app4, "claude-sonnet-4-6", "short prompt").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M31_SERVED");
    assert_eq!(m4_hits4.load(Ordering::SeqCst), 0);
    assert_eq!(m31_hits4.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn headroom_scaled_max_prompt_tokens_e2e_expands_only_at_high_headroom() {
    if skip_if_localhost_bind_unavailable(
        "headroom_scaled_max_prompt_tokens_e2e_expands_only_at_high_headroom",
    ) {
        return;
    }
    let gate = json!({
        "maxPromptTokens": 200,
        "maxPromptTokensAtFullQuota": 1200,
        "quotaSource": "minimax_plan",
        "minIntervalRemainingPct": 50.0,
        "promoteToFront": false
    });
    let medium_prompt = "token ".repeat(600);

    // 55% interval -> ceiling = 200 + 1000*(5/50) = 300 -> medium_prompt gated out -> M3.1-Flash.
    let (zai_url, _) = spawn_zai_429_upstream().await;
    let (minimax_url, m4_hits, m31_hits) = spawn_minimax_upstream().await;
    let (quota_url, _, _) = spawn_remains_percent_server(
        StatusCode::OK,
        json!({
            "base_resp": {"status_code": 0},
            "model_remains": [{
                "model_name": "general",
                "current_interval_remaining_percent": 55.0,
                "current_weekly_remaining_percent": 90.0
            }]
        }),
    )
    .await;
    let (app, tracker) = build_app_with_pollers(load_config_with_gate(
        &zai_url,
        &minimax_url,
        &quota_url,
        gate.clone(),
    ));
    wait_for_snapshot(&tracker, "minimax_plan").await;
    let (status, body) = send_message(&app, "claude-sonnet-4-6", &medium_prompt).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M31_SERVED");
    assert_eq!(m4_hits.load(Ordering::SeqCst), 0);
    assert_eq!(m31_hits.load(Ordering::SeqCst), 1);

    // 95% interval + 80% weekly -> ceiling = 200 + 1000*(45/50) = 1100 -> medium_prompt admitted -> M4.
    let (zai_url2, _) = spawn_zai_429_upstream().await;
    let (minimax_url2, m4_hits2, m31_hits2) = spawn_minimax_upstream().await;
    let (quota_url2, _, _) = spawn_remains_percent_server(
        StatusCode::OK,
        json!({
            "base_resp": {"status_code": 0},
            "model_remains": [{
                "model_name": "general",
                "current_interval_remaining_percent": 95.0,
                "current_weekly_remaining_percent": 80.0
            }]
        }),
    )
    .await;
    let (app2, tracker2) = build_app_with_pollers(load_config_with_gate(
        &zai_url2,
        &minimax_url2,
        &quota_url2,
        gate,
    ));
    wait_for_snapshot(&tracker2, "minimax_plan").await;
    let (status, body) = send_message(&app2, "claude-sonnet-4-6", &medium_prompt).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M4_SERVED");
    assert_eq!(m4_hits2.load(Ordering::SeqCst), 1);
    assert_eq!(m31_hits2.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn utc_window_override_e2e_enforces_peak_vs_offpeak_even_on_direct_pin() {
    if skip_if_localhost_bind_unavailable(
        "utc_window_override_e2e_enforces_peak_vs_offpeak_even_on_direct_pin",
    ) {
        return;
    }
    let now_hour = ((std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        / 3600)
        % 24) as u8;

    let (quota_url, _, _) = spawn_remains_percent_server(
        StatusCode::OK,
        json!({
            "base_resp": {"status_code": 0},
            "model_remains": [{
                "model_name": "general",
                "current_interval_remaining_percent": 25.0,
                "current_weekly_remaining_percent": 80.0
            }]
        }),
    )
    .await;

    // Case 1: Active 2-hour window covering now_hour relaxes floor to 10% -> direct pin hits M4.
    let (zai_url_offpeak, zai_hits_offpeak) = spawn_zai_ok_upstream().await;
    let (minimax_url_offpeak, m4_hits_offpeak, _) = spawn_minimax_upstream().await;
    let offpeak_gate = json!({
        "quotaSource": "minimax_plan",
        "minIntervalRemainingPct": 35.0,
        "bypassOnDirect": false,
        "windowOverrides": [{
            "startHourUtc": now_hour,
            "endHourUtc": (now_hour + 2) % 24,
            "minIntervalRemainingPct": 10.0
        }]
    });
    let (app_offpeak, tracker_offpeak) = build_app_with_pollers(load_config_with_gate(
        &zai_url_offpeak,
        &minimax_url_offpeak,
        &quota_url,
        offpeak_gate,
    ));
    wait_for_snapshot(&tracker_offpeak, "minimax_plan").await;
    let (status, body) = send_message(&app_offpeak, "minimax,MiniMax-M4", "short prompt").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M4_SERVED");
    assert_eq!(m4_hits_offpeak.load(Ordering::SeqCst), 1);
    assert_eq!(zai_hits_offpeak.load(Ordering::SeqCst), 0);

    // Case 2: Override covers future hours only -> base peak floor 35% + bypassOnDirect=false
    // gates out direct pin minimax,MiniMax-M4 at 25% -> falls back to Z.AI.
    let (zai_url_peak, zai_hits_peak) = spawn_zai_ok_upstream().await;
    let (minimax_url_peak, m4_hits_peak, _) = spawn_minimax_upstream().await;
    let peak_gate = json!({
        "quotaSource": "minimax_plan",
        "minIntervalRemainingPct": 35.0,
        "bypassOnDirect": false,
        "windowOverrides": [{
            "startHourUtc": (now_hour + 3) % 24,
            "endHourUtc": (now_hour + 5) % 24,
            "minIntervalRemainingPct": 10.0
        }]
    });
    let (app_peak, tracker_peak) = build_app_with_pollers(load_config_with_gate(
        &zai_url_peak,
        &minimax_url_peak,
        &quota_url,
        peak_gate,
    ));
    wait_for_snapshot(&tracker_peak, "minimax_plan").await;
    let (status, body) = send_message(&app_peak, "minimax,MiniMax-M4", "short prompt").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "ZAI_SERVED");
    assert_eq!(m4_hits_peak.load(Ordering::SeqCst), 0);
    assert_eq!(zai_hits_peak.load(Ordering::SeqCst), 1);
}

async fn send_payload(app: &Router, payload: Value) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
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

#[tokio::test]
async fn workload_gate_e2e_promotes_fresh_prompt_and_skips_tool_continuations() {
    if skip_if_localhost_bind_unavailable(
        "workload_gate_e2e_promotes_fresh_prompt_and_skips_tool_continuations",
    ) {
        return;
    }

    let (zai_url, zai_hits) = spawn_zai_ok_upstream().await;
    let (minimax_url, m4_hits, _) = spawn_minimax_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let config_json = json!({
        "Providers": [
            {
                "name": "tier_fast",
                "api_base_url": zai_url,
                "api_key": "fast-key",
                "models": ["glm-5.4"]
            },
            {
                "name": "tier_flagship",
                "api_base_url": minimax_url,
                "api_key": "flagship-key",
                "models": ["MiniMax-M4"]
            }
        ],
        "Router": {
            "default": "tier_fast,glm-5.4",
            "strictTierOrder": true,
            "tiers": [
                "tier_fast,glm-5.4",
                "tier_flagship,MiniMax-M4"
            ],
            "tierGates": {
                "tier_flagship,MiniMax-M4": {
                    "promoteToFront": true,
                    "excludeToolContinuations": true
                }
            }
        },
        "API_TIMEOUT_MS": 5000
    });
    std::fs::write(&path, serde_json::to_vec(&config_json).unwrap()).unwrap();
    let config = ccr_rust::config::Config::from_file(path.to_str().unwrap()).unwrap();
    let state = ccr_rust::router::AppState::from_config(config).unwrap();
    let app = Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .with_state(state);

    // Fresh user prompt promotes to tier_flagship.
    let (status, body) = send_payload(
        &app,
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "Investigate why tests failed"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M4_SERVED");
    assert_eq!(m4_hits.load(Ordering::SeqCst), 1);
    assert_eq!(zai_hits.load(Ordering::SeqCst), 0);

    // Pure tool_result continuation skips tier_flagship and routes directly to tier_fast.
    let (status, body) = send_payload(
        &app,
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 64,
            "messages": [
                {"role": "user", "content": "Run tests"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_1", "name": "bash", "input": {"cmd": "ls"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_1", "content": "ok"}]}
            ]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "ZAI_SERVED");
    assert_eq!(m4_hits.load(Ordering::SeqCst), 1);
    assert_eq!(zai_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn workload_gate_e2e_enforces_exclude_images_require_thinking_and_max_messages() {
    if skip_if_localhost_bind_unavailable(
        "workload_gate_e2e_enforces_exclude_images_require_thinking_and_max_messages",
    ) {
        return;
    }

    let (zai_url, zai_hits) = spawn_zai_ok_upstream().await;
    let (minimax_url, m4_hits, _) = spawn_minimax_upstream().await;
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
                "api_key": "mm-key",
                "models": ["MiniMax-M4"]
            }
        ],
        "Router": {
            "default": "zai,glm-5.4",
            "strictTierOrder": true,
            "tiers": [
                "zai,glm-5.4",
                "minimax,MiniMax-M4"
            ],
            "tierGates": {
                "minimax,MiniMax-M4": {
                    "promoteToFront": true,
                    "excludeImages": true,
                    "requireThinking": true,
                    "maxMessageCount": 3
                }
            }
        },
        "API_TIMEOUT_MS": 5000
    });
    std::fs::write(&path, serde_json::to_vec(&config_json).unwrap()).unwrap();
    let config = ccr_rust::config::Config::from_file(path.to_str().unwrap()).unwrap();
    let state = ccr_rust::router::AppState::from_config(config).unwrap();
    let app = Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .with_state(state);

    // 1. Thinking enabled + no images + <= 3 messages -> hits MiniMax-M4.
    let (status, body) = send_payload(
        &app,
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 64,
            "thinking": {"type": "enabled", "budget_tokens": 1024},
            "messages": [{"role": "user", "content": "Solve this"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M4_SERVED");
    assert_eq!(m4_hits.load(Ordering::SeqCst), 1);
    assert_eq!(zai_hits.load(Ordering::SeqCst), 0);

    // 2. Non-thinking request -> skips MiniMax-M4 -> routes to Z.AI.
    let (status, body) = send_payload(
        &app,
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "No thinking"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "ZAI_SERVED");
    assert_eq!(m4_hits.load(Ordering::SeqCst), 1);
    assert_eq!(zai_hits.load(Ordering::SeqCst), 1);

    // 3. Image-bearing request (even with thinking enabled) -> skips MiniMax-M4 -> routes to Z.AI.
    let (status, body) = send_payload(
        &app,
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 64,
            "thinking": {"type": "enabled", "budget_tokens": 1024},
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "What is in this screenshot?"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}}
                ]
            }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "ZAI_SERVED");
    assert_eq!(m4_hits.load(Ordering::SeqCst), 1);
    assert_eq!(zai_hits.load(Ordering::SeqCst), 2);

    // 4. Deep conversation (4 messages > maxMessageCount 3) -> skips MiniMax-M4 -> routes to Z.AI.
    let (status, body) = send_payload(
        &app,
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 64,
            "thinking": {"type": "enabled", "budget_tokens": 1024},
            "messages": [
                {"role": "user", "content": "turn 1"},
                {"role": "assistant", "content": "reply 1"},
                {"role": "user", "content": "turn 2"},
                {"role": "assistant", "content": "reply 2"}
            ]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "ZAI_SERVED");
    assert_eq!(m4_hits.load(Ordering::SeqCst), 1);
    assert_eq!(zai_hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn workload_gate_e2e_enforces_min_prompt_tokens() {
    if skip_if_localhost_bind_unavailable("workload_gate_e2e_enforces_min_prompt_tokens") {
        return;
    }

    let (zai_url, zai_hits) = spawn_zai_ok_upstream().await;
    let (minimax_url, m4_hits, _) = spawn_minimax_upstream().await;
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
                "api_key": "mm-key",
                "models": ["MiniMax-M4"]
            }
        ],
        "Router": {
            "default": "zai,glm-5.4",
            "strictTierOrder": true,
            "tiers": [
                "zai,glm-5.4",
                "minimax,MiniMax-M4"
            ],
            "tierGates": {
                "minimax,MiniMax-M4": {
                    "promoteToFront": true,
                    "minPromptTokens": 200
                }
            }
        },
        "API_TIMEOUT_MS": 5000
    });
    std::fs::write(&path, serde_json::to_vec(&config_json).unwrap()).unwrap();
    let config = ccr_rust::config::Config::from_file(path.to_str().unwrap()).unwrap();
    let state = ccr_rust::router::AppState::from_config(config).unwrap();
    let app = Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .with_state(state);

    // 1. Short prompt (< 200 estimated tokens) skips MiniMax-M4 -> routes to Z.AI.
    let (status, body) = send_message(&app, "claude-sonnet-4-6", "short prompt").await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "ZAI_SERVED");
    assert_eq!(zai_hits.load(Ordering::SeqCst), 1);
    assert_eq!(m4_hits.load(Ordering::SeqCst), 0);

    // 2. Large prompt (>= 200 estimated tokens) satisfies minPromptTokens -> promotes to MiniMax-M4.
    let large_prompt = "token ".repeat(600);
    let (status, body) = send_message(&app, "claude-sonnet-4-6", &large_prompt).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(response_text(&body), "M4_SERVED");
    assert_eq!(zai_hits.load(Ordering::SeqCst), 1);
    assert_eq!(m4_hits.load(Ordering::SeqCst), 1);
}

async fn spawn_capturing_openai_upstream() -> (String, Arc<Mutex<Vec<Value>>>) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let store = captured.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move |Json(body): Json<Value>| {
            let store = store.clone();
            async move {
                store.lock().unwrap().push(body);
                Json(json!({
                    "id": "resp_openai",
                    "object": "chat.completion",
                    "created": 1,
                    "model": "glm-5.4",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "OPENAI_OK"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), captured)
}

async fn spawn_capturing_anthropic_upstream() -> (String, Arc<Mutex<Vec<Value>>>) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let store = captured.clone();
    let app = Router::new().route(
        "/messages",
        post(move |Json(body): Json<Value>| {
            let store = store.clone();
            async move {
                store.lock().unwrap().push(body);
                Json(json!({
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [{"type": "text", "text": "ANTHROPIC_OK"}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 10, "output_tokens": 5}
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), captured)
}

#[tokio::test]
async fn reasoning_policy_e2e_modulates_openai_tool_continuation_and_bypasses_strict() {
    if skip_if_localhost_bind_unavailable(
        "reasoning_policy_e2e_modulates_openai_tool_continuation_and_bypasses_strict",
    ) {
        return;
    }

    let (zai_url, captured) = spawn_capturing_openai_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let config_json = json!({
        "Providers": [
            {
                "name": "zai",
                "api_base_url": zai_url,
                "api_key": "zai-key",
                "protocol": "openai",
                "models": ["glm-5.4"]
            }
        ],
        "Router": {
            "default": "zai,glm-5.4",
            "tiers": ["zai,glm-5.4"],
            "tierGates": {
                "zai,glm-5.4": {
                    "reasoningPolicy": {
                        "toolContinuationMaxEffort": "low",
                        "bypassOnStrict": true
                    }
                }
            }
        },
        "API_TIMEOUT_MS": 5000
    });
    std::fs::write(&path, serde_json::to_vec(&config_json).unwrap()).unwrap();
    let config = ccr_rust::config::Config::from_file(path.to_str().unwrap()).unwrap();
    let state = ccr_rust::router::AppState::from_config(config).unwrap();
    let app = Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .with_state(state);

    // 1. Fresh user turn keeps requested high effort.
    let (status, _) = send_payload(
        &app,
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 64,
            "output_config": {"effort": "high"},
            "messages": [{"role": "user", "content": "Analyze this architecture"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // 2. Tool-result continuation modulates "high" -> "low".
    let tool_messages = json!([
        {"role": "user", "content": "Run tests"},
        {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_1", "name": "bash", "input": {"cmd": "ls"}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_1", "content": "ok"}]}
    ]);
    let (status, _) = send_payload(
        &app,
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 64,
            "output_config": {"effort": "high"},
            "messages": tool_messages.clone()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // 3. Strict request bypasses modulation on the same tool-result continuation.
    let (status, _) = send_payload(
        &app,
        json!({
            "model": "strict:zai,glm-5.4",
            "max_tokens": 64,
            "output_config": {"effort": "high"},
            "messages": tool_messages
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let bodies = captured.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[0]["reasoning_effort"], "high");
    assert_eq!(bodies[1]["reasoning_effort"], "low");
    assert_eq!(bodies[2]["reasoning_effort"], "high");
}

#[tokio::test]
async fn reasoning_policy_e2e_clamps_anthropic_budget_and_preserves_history_thinking_blocks() {
    if skip_if_localhost_bind_unavailable(
        "reasoning_policy_e2e_clamps_anthropic_budget_and_preserves_history_thinking_blocks",
    ) {
        return;
    }

    let (ant_url, captured) = spawn_capturing_anthropic_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let config_json = json!({
        "Providers": [
            {
                "name": "anthropic",
                "api_base_url": ant_url,
                "api_key": "ant-key",
                "protocol": "anthropic",
                "models": ["claude-sonnet-4-6"]
            }
        ],
        "Router": {
            "default": "anthropic,claude-sonnet-4-6",
            "tiers": ["anthropic,claude-sonnet-4-6"],
            "tierGates": {
                "anthropic,claude-sonnet-4-6": {
                    "reasoningPolicy": {
                        "maxEffort": "medium",
                        "maxThinkingBudgetTokens": 4096
                    }
                }
            }
        },
        "API_TIMEOUT_MS": 5000
    });
    std::fs::write(&path, serde_json::to_vec(&config_json).unwrap()).unwrap();
    let config = ccr_rust::config::Config::from_file(path.to_str().unwrap()).unwrap();
    let state = ccr_rust::router::AppState::from_config(config).unwrap();
    let app = Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .with_state(state);

    let historical_messages = json!([
        {"role": "user", "content": "Solve step by step"},
        {
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": "prior reasoning", "signature": "sig_verbatim_123"},
                {"type": "redacted_thinking", "data": "opaque_blob_456"},
                {"type": "text", "text": "Intermediate answer"}
            ]
        },
        {"role": "user", "content": "Refine the answer"}
    ]);

    let (status, body) = send_payload(
        &app,
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 8192,
            "thinking": {"type": "enabled", "budget_tokens": 16000},
            "output_config": {"effort": "high"},
            "messages": historical_messages.clone()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");

    let bodies = captured.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["output_config"]["effort"], "medium");
    assert_eq!(bodies[0]["thinking"]["budget_tokens"], 4096);
    assert_eq!(bodies[0]["messages"], historical_messages);
}

#[tokio::test]
async fn reasoning_policy_e2e_defaults_claude_compaction_to_low_effort() {
    if skip_if_localhost_bind_unavailable(
        "reasoning_policy_e2e_defaults_claude_compaction_to_low_effort",
    ) {
        return;
    }

    let (ant_url, captured) = spawn_capturing_anthropic_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let config_json = json!({
        "Providers": [
            {
                "name": "anthropic",
                "api_base_url": ant_url,
                "api_key": "ant-key",
                "protocol": "anthropic",
                "models": ["claude-sonnet-4-6"]
            }
        ],
        "Router": {
            "default": "anthropic,claude-sonnet-4-6",
            "tiers": ["anthropic,claude-sonnet-4-6"],
            "tierGates": {
                "anthropic,claude-sonnet-4-6": {
                    "reasoningPolicy": {
                        "maxEffort": "high"
                    }
                }
            }
        },
        "API_TIMEOUT_MS": 5000
    });
    std::fs::write(&path, serde_json::to_vec(&config_json).unwrap()).unwrap();
    let config = ccr_rust::config::Config::from_file(path.to_str().unwrap()).unwrap();
    let state = ccr_rust::router::AppState::from_config(config).unwrap();
    let app = Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .with_state(state);

    // An ordinary turn keeps the client's high effort.
    let (status, body) = send_payload(
        &app,
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 64,
            "output_config": {"effort": "high"},
            "messages": [{"role": "user", "content": "Analyze this architecture"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");

    // Claude Code's summary-generation request carries the compaction prompt
    // as its final user message; the default cap is low.
    let (status, body) = send_payload(
        &app,
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 4096,
            "output_config": {"effort": "high"},
            "messages": [{
                "role": "user",
                "content": "Your task is to create a detailed summary of the conversation so far, including all requests."
            }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");

    let bodies = captured.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["output_config"]["effort"], "high");
    assert_eq!(bodies[1]["output_config"]["effort"], "low");
}

async fn spawn_streaming_capable_openai_upstream() -> String {
    let app = Router::new().route(
        "/chat/completions",
        post(move |Json(body): Json<Value>| async move {
            let wants_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
            if wants_stream {
                let chunk1 = json!({
                    "id": "chatcmpl_stream_1",
                    "object": "chat.completion.chunk",
                    "created": 1,
                    "model": "glm-5.4",
                    "choices": [{
                        "index": 0,
                        "delta": {"role": "assistant", "content": "STREAM_OK"},
                        "finish_reason": null
                    }]
                });
                let chunk2 = json!({
                    "id": "chatcmpl_stream_1",
                    "object": "chat.completion.chunk",
                    "created": 1,
                    "model": "glm-5.4",
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                });
                let sse = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n");
                (
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    sse,
                )
                    .into_response()
            } else {
                Json(json!({
                    "id": "chatcmpl_json_1",
                    "object": "chat.completion",
                    "created": 1,
                    "model": "glm-5.4",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "JSON_OK"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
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
    format!("http://{addr}")
}

#[tokio::test]
async fn cache_economics_header_e2e_preserves_metadata_across_messages_chat_and_responses() {
    if skip_if_localhost_bind_unavailable(
        "cache_economics_header_e2e_preserves_metadata_across_messages_chat_and_responses",
    ) {
        return;
    }

    let zai_url = spawn_streaming_capable_openai_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let config_json = json!({
        "Providers": [
            {
                "name": "zai",
                "api_base_url": zai_url,
                "api_key": "zai-key",
                "protocol": "openai",
                "models": ["glm-5.4"],
                "cacheReadDiscount": 0.12,
                "cacheWriteMultiplier": 1.0,
                "effortInCacheKey": true
            }
        ],
        "Router": {
            "default": "zai,glm-5.4",
            "tiers": ["zai,glm-5.4"],
            "quotaSources": {
                "zai_plan": {
                    "kind": "file_snapshot",
                    "snapshotFile": "/tmp/zai-quota.json",
                    "staleAfterMs": 60000
                }
            },
            "tierGates": {
                "zai,glm-5.4": {
                    "quotaSource": "zai_plan",
                    "minIntervalRemainingPct": 20.0,
                    "minWeeklyRemainingPct": 25.0,
                    "maxPromptTokens": 100000,
                    "maxPromptTokensAtFullQuota": 180000
                }
            }
        },
        "API_TIMEOUT_MS": 5000
    });
    std::fs::write(&path, serde_json::to_vec(&config_json).unwrap()).unwrap();
    let config = ccr_rust::config::Config::from_file(path.to_str().unwrap()).unwrap();
    let state = ccr_rust::router::AppState::from_config(config).unwrap();
    state.quota_tracker.update(
        "zai_plan",
        ccr_rust::quota::QuotaSnapshot::new(Some(60.0), Some(50.0)),
    );

    let app = Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .route(
            "/v1/chat/completions",
            post(ccr_rust::router::handle_chat_completions),
        )
        .route("/v1/responses", post(ccr_rust::router::handle_responses))
        .with_state(state);

    let cases = [
        (
            "/v1/messages",
            json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": 64,
                "stream": false,
                "messages": [{"role": "user", "content": "hi"}]
            }),
            "JSON_OK",
        ),
        (
            "/v1/messages",
            json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": 64,
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}]
            }),
            "STREAM_OK",
        ),
        (
            "/v1/chat/completions",
            json!({
                "model": "zai,glm-5.4",
                "stream": false,
                "messages": [{"role": "user", "content": "hi"}]
            }),
            "JSON_OK",
        ),
        (
            "/v1/chat/completions",
            json!({
                "model": "zai,glm-5.4",
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}]
            }),
            "STREAM_OK",
        ),
        (
            "/v1/responses",
            json!({
                "model": "zai,glm-5.4",
                "stream": false,
                "input": "hi"
            }),
            "JSON_OK",
        ),
        (
            "/v1/responses",
            json!({
                "model": "zai,glm-5.4",
                "stream": true,
                "input": "hi"
            }),
            "STREAM_OK",
        ),
    ];

    for (uri, payload, expected_text) in cases {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "uri={uri}");
        assert_eq!(
            resp.headers()
                .get("x-ccr-tier")
                .and_then(|v| v.to_str().ok()),
            Some("zai"),
            "missing x-ccr-tier on {uri} payload={payload}"
        );
        let econ_raw = resp
            .headers()
            .get("x-ccr-cache-economics")
            .unwrap_or_else(|| panic!("missing x-ccr-cache-economics on {uri} payload={payload}"))
            .to_str()
            .unwrap()
            .to_string();
        let econ: Value = serde_json::from_str(&econ_raw).unwrap();
        assert_eq!(econ["tier"], "zai,glm-5.4", "uri={uri}");
        assert_eq!(econ["provider"], "zai", "uri={uri}");
        assert_eq!(econ["alpha"], 0.12, "uri={uri}");
        assert_eq!(econ["beta"], 1.0, "uri={uri}");
        assert_eq!(econ["effort_in_cache_key"], true, "uri={uri}");
        assert_eq!(econ["effective_max_prompt_tokens"], 140000, "uri={uri}");
        assert_eq!(econ["interval_remaining_pct"], 60.0, "uri={uri}");
        assert_eq!(econ["weekly_remaining_pct"], 50.0, "uri={uri}");

        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body_str = String::from_utf8_lossy(&body_bytes);
        assert!(
            body_str.contains(expected_text),
            "expected '{expected_text}' in response for {uri}: {body_str}"
        );
    }
}

async fn spawn_zai_500_upstream() -> String {
    let app = Router::new().route(
        "/chat/completions",
        post(|| async {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": {"message": "upstream internal error"}})),
            )
                .into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn cache_economics_header_e2e_attaches_on_forced_non_streaming_pseudo_sse_and_omits_on_error()
{
    if skip_if_localhost_bind_unavailable(
        "cache_economics_header_e2e_attaches_on_forced_non_streaming_pseudo_sse_and_omits_on_error",
    ) {
        return;
    }

    // 1. forceNonStreaming: true + stream: true -> enters pseudo-SSE branch (router/mod.rs)
    // and attaches x-ccr-cache-economics alongside the wrapped SSE body.
    let zai_url = spawn_streaming_capable_openai_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let forced_cfg_path = dir.path().join("forced_non_streaming.json");
    std::fs::write(
        &forced_cfg_path,
        serde_json::to_vec(&json!({
            "Providers": [
                {
                    "name": "zai",
                    "api_base_url": zai_url,
                    "api_key": "zai-key",
                    "protocol": "openai",
                    "models": ["glm-5.4"],
                    "cacheReadDiscount": 0.12,
                    "cacheWriteMultiplier": 1.0,
                    "effortInCacheKey": true
                }
            ],
            "Router": {
                "default": "zai,glm-5.4",
                "tiers": ["zai,glm-5.4"],
                "forceNonStreaming": true
            },
            "API_TIMEOUT_MS": 5000
        }))
        .unwrap(),
    )
    .unwrap();
    let forced_config =
        ccr_rust::config::Config::from_file(forced_cfg_path.to_str().unwrap()).unwrap();
    let forced_state = ccr_rust::router::AppState::from_config(forced_config).unwrap();
    let forced_app = Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .with_state(forced_state);

    let resp = forced_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "claude-sonnet-4-6",
                        "max_tokens": 64,
                        "stream": true,
                        "messages": [{"role": "user", "content": "hi"}]
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let content_type = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.contains("text/event-stream"),
        "expected text/event-stream on forced-non-streaming pseudo-SSE response, got {content_type}"
    );
    let econ_raw = resp
        .headers()
        .get("x-ccr-cache-economics")
        .expect("missing x-ccr-cache-economics on forced-non-streaming pseudo-SSE response")
        .to_str()
        .unwrap()
        .to_string();
    let econ: Value = serde_json::from_str(&econ_raw).unwrap();
    assert_eq!(econ["tier"], "zai,glm-5.4");
    assert_eq!(econ["provider"], "zai");
    assert_eq!(econ["alpha"], 0.12);
    assert_eq!(econ["beta"], 1.0);
    assert_eq!(econ["effort_in_cache_key"], true);

    let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body_str = String::from_utf8_lossy(&body_bytes);
    assert!(
        body_str.contains("event: message_start")
            && body_str.contains("JSON_OK")
            && body_str.contains("event: message_stop"),
        "expected pseudo-SSE events wrapping non-streaming JSON_OK response, got: {body_str}"
    );

    // 2. Upstream 500 -> non-success response must NOT carry x-ccr-cache-economics.
    let err_500_url = spawn_zai_500_upstream().await;
    let err_500_cfg_path = dir.path().join("upstream_500.json");
    std::fs::write(
        &err_500_cfg_path,
        serde_json::to_vec(&json!({
            "Providers": [
                {
                    "name": "zai",
                    "api_base_url": err_500_url,
                    "api_key": "zai-key",
                    "protocol": "openai",
                    "models": ["glm-5.4"],
                    "cacheReadDiscount": 0.12,
                    "cacheWriteMultiplier": 1.0,
                    "effortInCacheKey": true
                }
            ],
            "Router": {
                "default": "zai,glm-5.4",
                "tiers": ["zai,glm-5.4"],
                "tierRetries": {
                    "zai,glm-5.4": { "max_retries": 0 }
                }
            },
            "API_TIMEOUT_MS": 5000
        }))
        .unwrap(),
    )
    .unwrap();
    let err_500_config =
        ccr_rust::config::Config::from_file(err_500_cfg_path.to_str().unwrap()).unwrap();
    let err_500_state = ccr_rust::router::AppState::from_config(err_500_config).unwrap();
    let err_500_app = Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .route(
            "/v1/chat/completions",
            post(ccr_rust::router::handle_chat_completions),
        )
        .route("/v1/responses", post(ccr_rust::router::handle_responses))
        .with_state(err_500_state);

    for (uri, payload) in [
        (
            "/v1/messages",
            json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": 64,
                "stream": false,
                "messages": [{"role": "user", "content": "hi"}]
            }),
        ),
        (
            "/v1/chat/completions",
            json!({
                "model": "zai,glm-5.4",
                "stream": false,
                "messages": [{"role": "user", "content": "hi"}]
            }),
        ),
        (
            "/v1/responses",
            json!({
                "model": "zai,glm-5.4",
                "stream": false,
                "input": "hi"
            }),
        ),
    ] {
        let resp = err_500_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            !resp.status().is_success(),
            "expected error status on {uri}, got {}",
            resp.status()
        );
        assert!(
            resp.headers().get("x-ccr-cache-economics").is_none(),
            "x-ccr-cache-economics must not be attached to error response on {uri}"
        );
    }

    // 3. Upstream 429 passthrough -> non-200 response must NOT carry x-ccr-cache-economics.
    let (err_429_url, _hits) = spawn_zai_429_upstream().await;
    let err_429_cfg_path = dir.path().join("upstream_429.json");
    std::fs::write(
        &err_429_cfg_path,
        serde_json::to_vec(&json!({
            "Providers": [
                {
                    "name": "zai",
                    "api_base_url": err_429_url,
                    "api_key": "zai-key",
                    "protocol": "openai",
                    "models": ["glm-5.4"]
                }
            ],
            "Router": {
                "default": "zai,glm-5.4",
                "tiers": ["zai,glm-5.4"]
            },
            "API_TIMEOUT_MS": 5000
        }))
        .unwrap(),
    )
    .unwrap();
    let err_429_config =
        ccr_rust::config::Config::from_file(err_429_cfg_path.to_str().unwrap()).unwrap();
    let err_429_state = ccr_rust::router::AppState::from_config(err_429_config).unwrap();
    let err_429_app = Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .with_state(err_429_state);

    let resp_429 = err_429_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "claude-sonnet-4-6",
                        "max_tokens": 64,
                        "stream": false,
                        "messages": [{"role": "user", "content": "hi"}]
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_429.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        resp_429.headers().get("x-ccr-cache-economics").is_none(),
        "x-ccr-cache-economics must not be attached to 429 passthrough response"
    );
}
