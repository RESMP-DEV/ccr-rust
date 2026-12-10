// SPDX-License-Identifier: AGPL-3.0-or-later

//! Integration tests for Phase 3C zero-restart hot-reload:
//! `ReloadCoordinator`, `POST /admin/reload` (local-only + CSRF `Origin` guard),
//! atomic fail-closed validation/auth-invariant rejection, boot-only diff
//! warnings, `QuotaPollerSupervisor` stop/prune/respawn, and Unix `SIGHUP`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::middleware;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use bytes::Bytes;
use futures::StreamExt;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};
use tokio_stream::wrappers::ReceiverStream;
#[cfg(unix)]
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use tower_http::cors::CorsLayer;

use ccr_rust::config::Config;
#[cfg(unix)]
use ccr_rust::reload::spawn_sighup_handler;
use ccr_rust::reload::{handle_admin_reload, ReloadCoordinator, ReloadReport};
use ccr_rust::router::{handle_messages, list_models, require_client_auth, AppState};

fn skip_if_localhost_bind_unavailable(test_name: &str) -> bool {
    if std::net::TcpListener::bind("127.0.0.1:0").is_ok() {
        return false;
    }
    eprintln!("Skipping {test_name}: cannot bind localhost sockets in this environment");
    true
}

fn write_json_atomic(path: &Path, value: &Value) {
    let parent = path.parent().expect("config path must have parent");
    let tmp_path = parent.join(format!(".tmp-{}.json", uuid::Uuid::new_v4().as_simple()));
    std::fs::write(&tmp_path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
    std::fs::rename(&tmp_path, path).unwrap();
}

fn build_local_router(state: AppState, coordinator: Arc<ReloadCoordinator>) -> Router {
    Router::new()
        .route("/v1/messages", post(handle_messages))
        .route("/v1/models", get(list_models))
        .route(
            "/admin/reload",
            post(handle_admin_reload).with_state(coordinator),
        )
        .layer(CorsLayer::permissive())
        .with_state(state)
}

fn build_auth_router(state: AppState) -> Router {
    Router::new()
        .route("/v1/messages", post(handle_messages))
        .route("/v1/models", get(list_models))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_client_auth,
        ))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

async fn start_gated_openai_sse_server(
    tail_gate: Arc<Notify>,
    upstream_closed: Arc<AtomicBool>,
) -> String {
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let tail_gate = tail_gate.clone();
            let upstream_closed = upstream_closed.clone();
            async move {
                let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                tokio::spawn(async move {
                    let first = format!(
                        "data: {}\n\n",
                        json!({
                            "id": "chatcmpl-tier-a",
                            "object": "chat.completion.chunk",
                            "created": 1730000000,
                            "model": "m_a",
                            "choices": [{
                                "index": 0,
                                "delta": {"role": "assistant", "content": "tier-a-head"},
                                "finish_reason": null
                            }]
                        })
                    );
                    if tx.send(Ok(Bytes::from(first))).await.is_err() {
                        upstream_closed.store(true, Ordering::SeqCst);
                        return;
                    }
                    tokio::select! {
                        _ = tail_gate.notified() => {}
                        _ = tx.closed() => {
                            upstream_closed.store(true, Ordering::SeqCst);
                            return;
                        }
                    }
                    let tail = format!(
                        "data: {}\n\ndata: [DONE]\n\n",
                        json!({
                            "id": "chatcmpl-tier-a",
                            "object": "chat.completion.chunk",
                            "created": 1730000000,
                            "model": "m_a",
                            "choices": [{
                                "index": 0,
                                "delta": {"content": "-tier-a-tail"},
                                "finish_reason": "stop"
                            }]
                        })
                    );
                    let _ = tx.send(Ok(Bytes::from(tail))).await;
                    upstream_closed.store(true, Ordering::SeqCst);
                });

                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(ReceiverStream::new(rx)))
                    .unwrap()
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn start_instant_openai_server(reply_text: &'static str, model_name: &'static str) -> String {
    let app = Router::new().route(
        "/chat/completions",
        post(move || async move {
            axum::Json(json!({
                "id": format!("chatcmpl-{model_name}"),
                "object": "chat.completion",
                "model": model_name,
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": reply_text},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 2, "completion_tokens": 2, "total_tokens": 4}
            }))
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn start_test_http_server(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn concurrent_sse_stream_finishes_on_old_policy_while_new_request_uses_reloaded_tier() {
    if skip_if_localhost_bind_unavailable(
        "concurrent_sse_stream_finishes_on_old_policy_while_new_request_uses_reloaded_tier",
    ) {
        return;
    }

    let tail_gate = Arc::new(Notify::new());
    let upstream_closed = Arc::new(AtomicBool::new(false));
    let tier_a_url =
        start_gated_openai_sse_server(tail_gate.clone(), upstream_closed.clone()).await;
    let tier_b_url = start_instant_openai_server("tier-b-ok", "m_b").await;

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let config_a = json!({
        "Providers": [
            {
                "name": "tier_a",
                "api_base_url": tier_a_url,
                "api_key": "key-a",
                "models": ["m_a"]
            },
            {
                "name": "tier_b",
                "api_base_url": tier_b_url,
                "api_key": "key-b",
                "models": ["m_b"]
            }
        ],
        "Router": {
            "default": "tier_a,m_a"
        },
        "API_TIMEOUT_MS": 5000
    });
    write_json_atomic(&config_path, &config_a);

    let config = Config::from_file(config_path.to_str().unwrap()).unwrap();
    let state = AppState::from_config(config).unwrap();
    let coordinator = Arc::new(ReloadCoordinator::new(config_path.clone(), state.clone()));
    let router_url = start_test_http_server(build_local_router(state, coordinator.clone())).await;

    let client = reqwest::Client::new();
    let stream_resp = client
        .post(format!("{router_url}/v1/messages"))
        .json(&json!({
            "model": "claude-3-5-sonnet-20241022",
            "max_tokens": 64,
            "stream": true,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stream_resp.status(), StatusCode::OK);

    let mut body_stream = stream_resp.bytes_stream();
    let mut sse_body = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !sse_body.contains("tier-a-head") {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for Tier A first SSE chunk: {sse_body}"
        );
        let next = timeout(remaining, body_stream.next())
            .await
            .expect("SSE chunk wait")
            .expect("SSE stream ended before first delta")
            .expect("SSE bytes");
        sse_body.push_str(&String::from_utf8_lossy(&next));
    }

    // While the Tier A SSE stream is open mid-flight, atomically rewrite config to Tier B and reload.
    let config_b = json!({
        "Providers": [
            {
                "name": "tier_b",
                "api_base_url": tier_b_url,
                "api_key": "key-b",
                "models": ["m_b"]
            }
        ],
        "Router": {
            "default": "tier_b,m_b"
        },
        "API_TIMEOUT_MS": 5000
    });
    write_json_atomic(&config_path, &config_b);

    let reload_resp = client
        .post(format!("{router_url}/admin/reload"))
        .send()
        .await
        .unwrap();
    assert_eq!(reload_resp.status(), StatusCode::OK);
    let report: ReloadReport = reload_resp.json().await.unwrap();
    assert_eq!(report.status, "reloaded");
    assert_eq!(report.generation, 1);
    assert_eq!(report.tiers, vec!["tier_b,m_b"]);
    assert!(report.warnings.is_empty());

    // A new request issued while the first SSE stream is still open must route to Tier B.
    let second_resp = client
        .post(format!("{router_url}/v1/messages"))
        .json(&json!({
            "model": "claude-3-5-sonnet-20241022",
            "max_tokens": 64,
            "stream": false,
            "messages": [{"role": "user", "content": "which tier?"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(second_resp.status(), StatusCode::OK);
    let second_body = second_resp.text().await.unwrap();
    assert!(
        second_body.contains("tier-b-ok"),
        "expected reloaded tier_b response, got: {second_body}"
    );

    // Release Tier A's tail barrier and verify the original open SSE stream finishes cleanly.
    tail_gate.notify_one();
    while let Some(chunk) = timeout(Duration::from_secs(3), body_stream.next())
        .await
        .expect("Tier A tail chunk")
    {
        let bytes = chunk.unwrap();
        sse_body.push_str(&String::from_utf8_lossy(&bytes));
    }
    assert!(
        sse_body.contains("-tier-a-tail"),
        "expected Tier A tail content, got: {sse_body}"
    );
    assert!(
        sse_body.contains("message_stop"),
        "expected message_stop on completed SSE stream, got: {sse_body}"
    );
    assert!(upstream_closed.load(Ordering::SeqCst));

    coordinator.shutdown().await;
}

#[tokio::test]
async fn failed_reload_preserves_prior_policy_and_auth_invariant_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let valid_config = json!({
        "CLIENT_API_KEY": "secret-key-1",
        "AUTH_HOST": "127.0.0.1",
        "AUTH_PORT": 3459,
        "Providers": [{
            "name": "mock",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "upstream-key",
            "models": ["model-v1"]
        }],
        "Router": {"default": "mock,model-v1"}
    });
    write_json_atomic(&config_path, &valid_config);

    let config = Config::from_file(config_path.to_str().unwrap()).unwrap();
    let state = AppState::from_config(config).unwrap();
    let coordinator = Arc::new(ReloadCoordinator::new(config_path.clone(), state.clone()));
    let local_app = build_local_router(state.clone(), coordinator.clone());
    let auth_app = build_auth_router(state.clone());

    // 1. Invalid JSON on disk must return 400 and preserve prior policy.
    std::fs::write(&config_path, b"{not valid json").unwrap();
    let bad_json_resp = local_app
        .clone()
        .oneshot(Request::post("/admin/reload").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(bad_json_resp.status(), StatusCode::BAD_REQUEST);
    let bad_json_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(bad_json_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(bad_json_body["error"]["type"], "reload_error");
    assert_eq!(bad_json_body["error"]["kind"], "config_load");
    assert_eq!(coordinator.generation(), 0);
    assert_eq!(
        state.policy_snapshot().config.backend_tiers(),
        vec!["mock,model-v1"]
    );

    // 2. Dropping AUTH_PORT + CLIENT_API_KEY while boot_infra.auth_port.is_some() must fail closed.
    let drop_auth_config = json!({
        "Providers": [{
            "name": "mock",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "upstream-key",
            "models": ["model-v2"]
        }],
        "Router": {"default": "mock,model-v2"}
    });
    write_json_atomic(&config_path, &drop_auth_config);
    let auth_drop_resp = local_app
        .clone()
        .oneshot(Request::post("/admin/reload").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(auth_drop_resp.status(), StatusCode::BAD_REQUEST);
    let auth_drop_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(auth_drop_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(auth_drop_body["error"]["type"], "reload_error");
    assert_eq!(auth_drop_body["error"]["kind"], "auth_invariant");
    assert_eq!(coordinator.generation(), 0);

    // Existing CLIENT_API_KEY still gates auth_app; unauthenticated still gets 401.
    let unauth = auth_app
        .clone()
        .oneshot(Request::get("/v1/models").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let valid_old = auth_app
        .clone()
        .oneshot(
            Request::get("/v1/models")
                .header("authorization", "Bearer secret-key-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(valid_old.status(), StatusCode::OK);

    // 3. Rotating CLIENT_API_KEY while keeping it non-empty succeeds and rotates live auth.
    let rotated_config = json!({
        "CLIENT_API_KEY": "secret-key-2",
        "AUTH_HOST": "127.0.0.1",
        "AUTH_PORT": 3459,
        "Providers": [{
            "name": "mock",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "upstream-key",
            "models": ["model-v2"]
        }],
        "Router": {"default": "mock,model-v2"}
    });
    write_json_atomic(&config_path, &rotated_config);
    let rotate_resp = local_app
        .oneshot(Request::post("/admin/reload").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(rotate_resp.status(), StatusCode::OK);
    assert_eq!(coordinator.generation(), 1);

    let old_key_rejected = auth_app
        .clone()
        .oneshot(
            Request::get("/v1/models")
                .header("authorization", "Bearer secret-key-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(old_key_rejected.status(), StatusCode::UNAUTHORIZED);

    let new_key_accepted = auth_app
        .oneshot(
            Request::get("/v1/models")
                .header("authorization", "Bearer secret-key-2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(new_key_accepted.status(), StatusCode::OK);

    coordinator.shutdown().await;
}

#[tokio::test]
async fn missing_config_file_returns_500_io_error_and_preserves_prior_policy() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let cfg = json!({
        "Providers": [{
            "name": "mock",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "upstream-key",
            "models": ["model-v1"]
        }],
        "Router": {"default": "mock,model-v1"}
    });
    write_json_atomic(&config_path, &cfg);

    let config = Config::from_file(config_path.to_str().unwrap()).unwrap();
    let state = AppState::from_config(config).unwrap();
    let coordinator = Arc::new(ReloadCoordinator::new(config_path.clone(), state.clone()));
    let local_app = build_local_router(state.clone(), coordinator.clone());

    std::fs::remove_file(&config_path).unwrap();

    let resp = local_app
        .oneshot(Request::post("/admin/reload").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["error"]["type"], "reload_error");
    assert_eq!(body["error"]["kind"], "io_error");
    assert_eq!(coordinator.generation(), 0);
    assert_eq!(
        state.policy_snapshot().config.backend_tiers(),
        vec!["mock,model-v1"]
    );

    coordinator.shutdown().await;
}

#[tokio::test]
async fn boot_only_diff_returns_200_with_warnings_and_clears_on_revert() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let boot_config = json!({
        "PORT": 3456,
        "API_TIMEOUT_MS": 5000,
        "Providers": [{
            "name": "mock",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "upstream-key",
            "models": ["m1"]
        }],
        "Router": {"default": "mock,m1"}
    });
    write_json_atomic(&config_path, &boot_config);

    let config = Config::from_file(config_path.to_str().unwrap()).unwrap();
    let state = AppState::from_config(config).unwrap();
    let coordinator = Arc::new(ReloadCoordinator::new(config_path.clone(), state.clone()));
    let app = build_local_router(state, coordinator.clone());

    let drifted_config = json!({
        "PORT": 4567,
        "API_TIMEOUT_MS": 12000,
        "Providers": [{
            "name": "mock",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "upstream-key",
            "models": ["m1"]
        }],
        "Router": {"default": "mock,m1"}
    });
    write_json_atomic(&config_path, &drifted_config);

    let drift_resp = app
        .clone()
        .oneshot(Request::post("/admin/reload").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(drift_resp.status(), StatusCode::OK);
    let drift_report: ReloadReport = serde_json::from_slice(
        &axum::body::to_bytes(drift_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(drift_report.generation, 1);
    assert!(
        drift_report.warnings.iter().any(|w| w.contains("PORT")),
        "expected PORT warning, got {:?}",
        drift_report.warnings
    );
    assert!(
        drift_report
            .warnings
            .iter()
            .any(|w| w.contains("API_TIMEOUT_MS")),
        "expected API_TIMEOUT_MS warning, got {:?}",
        drift_report.warnings
    );

    // Reverting boot-only fields back to boot values clears warnings cleanly.
    write_json_atomic(&config_path, &boot_config);
    let revert_resp = app
        .oneshot(Request::post("/admin/reload").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(revert_resp.status(), StatusCode::OK);
    let revert_report: ReloadReport = serde_json::from_slice(
        &axum::body::to_bytes(revert_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(revert_report.generation, 2);
    assert!(
        revert_report.warnings.is_empty(),
        "expected empty warnings after revert, got {:?}",
        revert_report.warnings
    );

    coordinator.shutdown().await;
}

#[tokio::test]
async fn admin_reload_is_404_on_auth_router_and_403_on_cross_origin() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let cfg = json!({
        "CLIENT_API_KEY": "secret-key",
        "AUTH_HOST": "127.0.0.1",
        "AUTH_PORT": 3459,
        "Providers": [{
            "name": "mock",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "upstream-key",
            "models": ["m1"]
        }],
        "Router": {"default": "mock,m1"}
    });
    write_json_atomic(&config_path, &cfg);

    let config = Config::from_file(config_path.to_str().unwrap()).unwrap();
    let state = AppState::from_config(config).unwrap();
    let coordinator = Arc::new(ReloadCoordinator::new(config_path.clone(), state.clone()));
    let local_app = build_local_router(state.clone(), coordinator.clone());
    let auth_app = build_auth_router(state);

    for bad_origin in ["https://evil.example", "http://localhost.evil.com", "null"] {
        let resp = local_app
            .clone()
            .oneshot(
                Request::post("/admin/reload")
                    .header("origin", bad_origin)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "expected 403 for origin {bad_origin}"
        );
    }

    for ok_origin in [
        Some("http://127.0.0.1:3456"),
        Some("http://[::1]:3456"),
        None,
    ] {
        let mut req = Request::post("/admin/reload");
        if let Some(origin) = ok_origin {
            req = req.header("origin", origin);
        }
        let resp = local_app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "expected 200 for origin {ok_origin:?}"
        );
    }

    // Authenticated router never mounts /admin/reload (404 even with valid Bearer key).
    let auth_resp = auth_app
        .oneshot(
            Request::post("/admin/reload")
                .header("authorization", "Bearer secret-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(auth_resp.status(), StatusCode::NOT_FOUND);

    coordinator.shutdown().await;
}

#[tokio::test]
async fn quota_pollers_stop_prune_removed_sources_and_respawn_on_reload() {
    let dir = tempfile::tempdir().unwrap();
    let snap_a_path = dir.path().join("snap_a.json");
    let snap_b_path = dir.path().join("snap_b.json");
    write_json_atomic(
        &snap_a_path,
        &json!({
            "interval_remaining_pct": 75.0,
            "weekly_remaining_pct": 80.0
        }),
    );
    write_json_atomic(
        &snap_b_path,
        &json!({
            "interval_remaining_pct": 42.0,
            "weekly_remaining_pct": 60.0
        }),
    );

    let config_path = dir.path().join("config.json");
    let config_a = json!({
        "Providers": [{
            "name": "p1",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "k1",
            "models": ["m1"]
        }],
        "Router": {
            "default": "p1,m1",
            "quotaSources": {
                "src_a": {
                    "kind": "file_snapshot",
                    "snapshotFile": snap_a_path.to_str().unwrap(),
                    "pollIntervalMs": 60000,
                    "staleAfterMs": 120000,
                    "requestTimeoutMs": 1000
                }
            }
        }
    });
    write_json_atomic(&config_path, &config_a);

    let config = Config::from_file(config_path.to_str().unwrap()).unwrap();
    let state = AppState::from_config(config).unwrap();
    let coordinator = Arc::new(ReloadCoordinator::new(config_path.clone(), state.clone()));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let snap_a = loop {
        if let Some(snap) = state
            .quota_tracker
            .snapshot_if_fresh("src_a", Duration::from_secs(60))
        {
            break snap;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "src_a initial quota poll did not populate in time"
        );
        sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(snap_a.interval_remaining_pct, Some(75.0));

    // Replace src_a with src_b on disk and reload.
    let config_b = json!({
        "Providers": [{
            "name": "p1",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "k1",
            "models": ["m1"]
        }],
        "Router": {
            "default": "p1,m1",
            "quotaSources": {
                "src_b": {
                    "kind": "file_snapshot",
                    "snapshotFile": snap_b_path.to_str().unwrap(),
                    "pollIntervalMs": 60000,
                    "staleAfterMs": 120000,
                    "requestTimeoutMs": 1000
                }
            }
        }
    });
    write_json_atomic(&config_path, &config_b);

    let report = coordinator.reload().await.unwrap();
    assert_eq!(report.quota_sources, vec!["src_b"]);
    assert!(
        state
            .quota_tracker
            .snapshot_if_fresh("src_a", Duration::from_secs(60))
            .is_none(),
        "removed quota source src_a must be pruned immediately on reload"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let snap_b = loop {
        if let Some(snap) = state
            .quota_tracker
            .snapshot_if_fresh("src_b", Duration::from_secs(60))
        {
            break snap;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "src_b quota poll did not populate after reload"
        );
        sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(snap_b.interval_remaining_pct, Some(42.0));

    coordinator.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn sighup_handler_registers_cancels_cleanly_and_live_binary_reloads_on_sighup() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let cfg_v1 = json!({
        "Providers": [{
            "name": "mock",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "k1",
            "models": ["model-v1"]
        }],
        "Router": {"default": "mock,model-v1"}
    });
    write_json_atomic(&config_path, &cfg_v1);

    let config = Config::from_file(config_path.to_str().unwrap()).unwrap();
    let state = AppState::from_config(config).unwrap();
    let coordinator = Arc::new(ReloadCoordinator::new(config_path.clone(), state));
    let shutdown = CancellationToken::new();
    let handle = spawn_sighup_handler(coordinator.clone(), shutdown.clone())
        .expect("SIGHUP handler must register on Unix");
    assert!(!handle.is_finished());
    shutdown.cancel();
    timeout(Duration::from_secs(2), handle)
        .await
        .expect("SIGHUP task must exit promptly on cancellation")
        .expect("SIGHUP task must not panic");
    coordinator.shutdown().await;

    if skip_if_localhost_bind_unavailable(
        "sighup_handler_registers_cancels_cleanly_and_live_binary_reloads_on_sighup",
    ) {
        return;
    }

    // Also exercise a real OS SIGHUP + SIGTERM cycle against an isolated ccr-rust child process.
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    let client = reqwest::Client::new();
    let stderr_path = dir.path().join("child.stderr.log");
    let read_stderr = || {
        std::fs::read_to_string(&stderr_path)
            .unwrap_or_else(|e| format!("<failed to read {}: {e}>", stderr_path.display()))
    };

    let (mut guard, port, pid) = {
        let mut started = None;
        for attempt in 1..=3 {
            let probe_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = probe_listener.local_addr().unwrap().port();
            drop(probe_listener);

            let stderr_file = std::fs::File::create(&stderr_path).unwrap();
            let child = std::process::Command::new(env!("CARGO_BIN_EXE_ccr-rust"))
                .arg("--config")
                .arg(config_path.to_str().unwrap())
                .arg("start")
                .arg("--host")
                .arg("127.0.0.1")
                .arg("--port")
                .arg(port.to_string())
                .arg("--shutdown-timeout")
                .arg("5")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::from(stderr_file))
                .spawn()
                .expect("spawn ccr-rust child process");
            let pid = child.id() as libc::pid_t;
            let mut guard = ChildGuard(Some(child));

            let base_url = format!("http://127.0.0.1:{port}");
            let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let mut healthy = false;
            let mut exited_early = None;
            loop {
                if let Some(status) = guard.0.as_mut().unwrap().try_wait().unwrap() {
                    exited_early = Some(status);
                    break;
                }
                if let Ok(resp) = client.get(format!("{base_url}/health")).send().await {
                    if resp.status() == StatusCode::OK {
                        healthy = true;
                        break;
                    }
                }
                if tokio::time::Instant::now() >= ready_deadline {
                    break;
                }
                sleep(Duration::from_millis(25)).await;
            }
            if healthy {
                started = Some((guard, port, pid));
                break;
            }
            let stderr_tail = read_stderr();
            if exited_early.is_some() && attempt < 3 {
                eprintln!(
                    "attempt {attempt} exited early ({exited_early:?}) on port {port}; retrying. stderr:\n{stderr_tail}"
                );
                continue;
            }
            panic!(
                "ccr-rust child failed to become healthy on {base_url} (attempt {attempt}, exited_early={exited_early:?}). stderr:\n{stderr_tail}"
            );
        }
        started.expect("child should become healthy within 3 attempts")
    };

    let base_url = format!("http://127.0.0.1:{port}");
    let models_v1 = client
        .get(format!("{base_url}/v1/models"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(models_v1.contains("model-v1"), "got: {models_v1}");

    let cfg_v2 = json!({
        "Providers": [{
            "name": "mock",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "k1",
            "models": ["model-v2"]
        }],
        "Router": {"default": "mock,model-v2"}
    });
    write_json_atomic(&config_path, &cfg_v2);

    let rc = unsafe { libc::kill(pid, libc::SIGHUP) };
    assert_eq!(rc, 0, "sending SIGHUP to child pid {pid} failed");

    let reload_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let body = client
            .get(format!("{base_url}/v1/models"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        if body.contains("model-v2") && !body.contains("model-v1") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < reload_deadline,
            "child did not serve reloaded model-v2 after SIGHUP; last body: {body}\nstderr:\n{}",
            read_stderr()
        );
        sleep(Duration::from_millis(25)).await;
    }

    let rc_term = unsafe { libc::kill(pid, libc::SIGTERM) };
    assert_eq!(rc_term, 0, "sending SIGTERM to child pid {pid} failed");
    let mut child = guard.0.take().unwrap();
    let status = tokio::task::spawn_blocking(move || child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(
        status.success(),
        "expected clean SIGTERM exit, got {status}; stderr:\n{}",
        read_stderr()
    );
}
