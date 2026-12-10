// SPDX-License-Identifier: AGPL-3.0-or-later
//! Tests for detecting provider errors embedded in HTTP 200 streaming responses.
//!
//! Some providers (e.g. Z.AI) return quota/overload errors as raw JSON inside a
//! `text/event-stream` 200 response instead of using HTTP 429/5xx status codes.
//! CCR-Rust must detect these and cascade to the next tier.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::Router;
use serde_json::json;
use std::time::{Duration, Instant};
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn build_app(config: ccr_rust::config::Config) -> Router {
    let ewma_tracker = std::sync::Arc::new(ccr_rust::routing::EwmaTracker::new());
    let transformer_registry =
        std::sync::Arc::new(ccr_rust::transformer::TransformerRegistry::new());
    let active_streams = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ratelimit_tracker = std::sync::Arc::new(ccr_rust::ratelimit::RateLimitTracker::new());
    let state = ccr_rust::router::AppState {
        config,
        ewma_tracker,
        gp_router: None,
        transformer_registry,
        active_streams,
        max_streams: 512,
        ratelimit_tracker,
        circuit_breaker: std::sync::Arc::new(ccr_rust::circuit_breaker::CircuitBreaker::new()),
        admission_tracker: std::sync::Arc::new(ccr_rust::admission::AdmissionTracker::new()),
        retry_budget: std::sync::Arc::new(ccr_rust::retry_budget::RetryBudget::new()),
        sticky_sessions: std::sync::Arc::new(ccr_rust::stickiness::StickySessionTracker::new(
            std::time::Duration::from_secs(3600),
        )),
        thought_signatures: std::sync::Arc::new(ccr_rust::router::ThoughtSignatureCache::new()),
        quota_tracker: std::sync::Arc::new(ccr_rust::quota::QuotaTracker::new()),
        shutdown_timeout: 30,
        debug_capture: None,
    };
    Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .with_state(state)
}

fn skip_if_localhost_bind_unavailable(test_name: &str) -> bool {
    if std::net::TcpListener::bind("127.0.0.1:0").is_ok() {
        return false;
    }
    eprintln!("Skipping {test_name}: cannot bind localhost sockets");
    true
}

async fn spawn_upstream(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn slow_first_event_response() -> axum::response::Response {
    let stream = futures::stream::once(async {
        tokio::time::sleep(Duration::from_millis(250)).await;
        Ok::<_, std::io::Error>(bytes::Bytes::from(
            "data: {\"id\":\"slow\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m0\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"late\"},\"finish_reason\":null}]}\n\n",
        ))
    });

    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

async fn idle_after_first_event_response() -> axum::response::Response {
    let stream = futures::stream::unfold(0, |state| async move {
        match state {
            0 => Some((
                Ok::<_, std::io::Error>(bytes::Bytes::from(
                    "data: {\"id\":\"idle\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m0\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n",
                )),
                1,
            )),
            1 => {
                tokio::time::sleep(Duration::from_millis(250)).await;
                Some((Ok(bytes::Bytes::from("data: [DONE]\n\n")), 2))
            }
            _ => None,
        }
    });

    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

/// Z.AI returns a quota exhaustion error as an SSE frame inside an HTTP 200
/// `text/event-stream` body. The `stream: true` flag exercises
/// `check_stream_for_embedded_error` (the first-chunk peek path).
///
/// Tier-1's `.expect(1)` proves cascade occurred — if tier-0's embedded error
/// were missed, the request would fail instead of reaching tier-1.
#[tokio::test]
async fn stream_error_in_200_cascades_to_next_tier() {
    if skip_if_localhost_bind_unavailable("stream_error_in_200_cascades_to_next_tier") {
        return;
    }

    let tier0_server = MockServer::start().await;
    let tier1_server = MockServer::start().await;

    // tier-0 (Z.AI): returns 200 with error JSON wrapped in an SSE data frame
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    "data: {\"error\":{\"code\":\"1310\",\"message\":\"Weekly/Monthly Limit Exhausted. Your limit will reset at 2026-04-15 10:20:22\"}}\n\n",
                ),
        )
        .mount(&tier0_server)
        .await;

    // tier-1 (Wafer): returns a valid OpenAI response.
    // expect(1) proves cascade happened — tier-0 error was detected.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-ok",
            "object": "chat.completion",
            "created": 1234567890,
            "model": "qwen",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Hello from tier-1!"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })))
        .expect(1)
        .mount(&tier1_server)
        .await;

    let config = json!({
        "Providers": [
            {
                "name": "zai",
                "api_base_url": tier0_server.uri(),
                "api_key": "key0",
                "models": ["glm-5.1"]
            },
            {
                "name": "wafer",
                "api_base_url": tier1_server.uri(),
                "api_key": "key1",
                "models": ["qwen"]
            }
        ],
        "Router": {
            "default": "zai,glm-5.1",
            "think": "wafer,qwen",
            "tierRetries": {
                "tier-0": { "max_retries": 0 },
                "tier-1": { "max_retries": 0 }
            }
        },
        "API_TIMEOUT_MS": 5000
    });

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let cfg = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(cfg);

    let body = json!({
        "model": "auto",
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 100,
        "stream": true
    });

    let resp = app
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

    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "Request should succeed via tier-1 after tier-0 returns error in 200 stream"
    );
}

/// Z.AI overload error (code 1305) in a streaming 200 body should also
/// cascade. Uses raw JSON (no SSE `data:` prefix) to cover that variant.
///
/// Tier-1's `.expect(1)` proves cascade occurred.
#[tokio::test]
async fn overload_error_in_200_cascades() {
    if skip_if_localhost_bind_unavailable("overload_error_in_200_cascades") {
        return;
    }

    let tier0_server = MockServer::start().await;
    let tier1_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    r#"{"error":{"code":"1305","message":"Service temporarily overloaded, please try again later"}}"#,
                ),
        )
        .mount(&tier0_server)
        .await;

    // expect(1) proves cascade happened — tier-0 error was detected.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-ok",
            "object": "chat.completion",
            "created": 1234567890,
            "model": "qwen",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "recovered"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })))
        .expect(1)
        .mount(&tier1_server)
        .await;

    let config = json!({
        "Providers": [
            { "name": "zai", "api_base_url": tier0_server.uri(), "api_key": "k", "models": ["m0"] },
            { "name": "wafer", "api_base_url": tier1_server.uri(), "api_key": "k", "models": ["m1"] }
        ],
        "Router": {
            "default": "zai,m0",
            "think": "wafer,m1",
            "tierRetries": { "tier-0": { "max_retries": 0 }, "tier-1": { "max_retries": 0 } }
        },
        "API_TIMEOUT_MS": 5000
    });

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let cfg = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(cfg);

    let body = json!({
        "model": "auto",
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 100,
        "stream": true
    });

    let resp = app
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

    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn string_error_in_non_streaming_200_cascades() {
    if skip_if_localhost_bind_unavailable("string_error_in_non_streaming_200_cascades") {
        return;
    }

    let broken_server = MockServer::start().await;
    let recovery_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "data": {"error": "rate limited", "output": []}
        })))
        .expect(1)
        .mount(&broken_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-recovered",
            "object": "chat.completion",
            "created": 1234567890,
            "model": "m1",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "recovered"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 1}
        })))
        .expect(1)
        .mount(&recovery_server)
        .await;

    let config = json!({
        "Providers": [{
            "name": "broken",
            "api_base_url": broken_server.uri(),
            "api_key": "k",
            "models": ["m0"],
            "tier_name": "broken"
        }, {
            "name": "recovery",
            "api_base_url": recovery_server.uri(),
            "api_key": "k",
            "models": ["m1"],
            "tier_name": "recovery"
        }],
        "Router": {
            "default": "broken,m0",
            "tiers": ["broken,m0", "recovery,m1"],
            "tierRetries": {
                "broken": {"max_retries": 0},
                "recovery": {"max_retries": 0}
            }
        },
        "API_TIMEOUT_MS": 5000
    });
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let cfg = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(cfg);
    let request = json!({
        "model": "broken,m0",
        "messages": [{"role": "user", "content": "recover"}],
        "max_tokens": 32,
        "stream": false
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(response["content"][0]["text"], "recovered");
}

/// A valid response from tier-0 should NOT be treated as an error.
#[tokio::test]
async fn valid_200_response_not_treated_as_error() {
    if skip_if_localhost_bind_unavailable("valid_200_response_not_treated_as_error") {
        return;
    }

    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-ok",
            "object": "chat.completion",
            "created": 1234567890,
            "model": "test",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hello!"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let config = json!({
        "Providers": [
            { "name": "mock", "api_base_url": mock_server.uri(), "api_key": "k", "models": ["m"] }
        ],
        "Router": { "default": "mock,m" },
        "API_TIMEOUT_MS": 5000
    });

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let cfg = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(cfg);

    let body = json!({
        "model": "mock,m",
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 100
    });

    let resp = app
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

    assert_eq!(resp.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let resp_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    assert!(
        resp_json.get("content").is_some(),
        "Valid response should contain translated content"
    );
}

#[tokio::test]
async fn first_event_timeout_cascades_to_next_tier() {
    if skip_if_localhost_bind_unavailable("first_event_timeout_cascades_to_next_tier") {
        return;
    }

    let slow_url =
        spawn_upstream(Router::new().route("/chat/completions", post(slow_first_event_response)))
            .await;
    let fast_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-fast",
            "object": "chat.completion",
            "created": 1234567890,
            "model": "m1",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "fast path"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })))
        .expect(1)
        .mount(&fast_server)
        .await;

    let config = json!({
        "Providers": [
            { "name": "slow", "api_base_url": slow_url, "api_key": "k", "models": ["m0"] },
            { "name": "fast", "api_base_url": fast_server.uri(), "api_key": "k", "models": ["m1"] }
        ],
        "Router": {
            "default": "slow,m0",
            "tiers": ["slow,m0", "fast,m1"],
            "tierRetries": {
                "slow": {
                    "max_retries": 0,
                    "stream_first_event_timeout_ms": 50,
                    "stream_idle_timeout_ms": 1000
                },
                "fast": { "max_retries": 0 }
            }
        },
        "API_TIMEOUT_MS": 5000
    });

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let cfg = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(cfg);

    let body = json!({
        "model": "slow,m0",
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 100,
        "stream": true
    });

    let started = Instant::now();
    let resp = app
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

    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "first-event timeout should cascade well before the outer request timeout"
    );
}

#[tokio::test]
async fn stream_idle_timeout_emits_error_event() {
    if skip_if_localhost_bind_unavailable("stream_idle_timeout_emits_error_event") {
        return;
    }

    let upstream_url = spawn_upstream(
        Router::new().route("/chat/completions", post(idle_after_first_event_response)),
    )
    .await;

    let config = json!({
        "Providers": [
            { "name": "idle", "api_base_url": upstream_url, "api_key": "k", "models": ["m0"] }
        ],
        "Router": {
            "default": "idle,m0",
            "tierRetries": {
                "idle": {
                    "max_retries": 0,
                    "stream_first_event_timeout_ms": 1000,
                    "stream_idle_timeout_ms": 50
                }
            }
        },
        "API_TIMEOUT_MS": 5000
    });

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let cfg = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(cfg);

    let body = json!({
        "model": "idle,m0",
        "messages": [{"role": "user", "content": "hello"}],
        "max_tokens": 100,
        "stream": true
    });

    let resp = app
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

    assert_eq!(resp.status(), StatusCode::OK);

    let body_bytes = tokio::time::timeout(
        Duration::from_secs(2),
        axum::body::to_bytes(resp.into_body(), usize::MAX),
    )
    .await
    .expect("stream should terminate on CCR idle timeout")
    .unwrap();
    let body_text = String::from_utf8_lossy(&body_bytes);

    assert!(body_text.contains("hello"));
    assert!(body_text.contains("timeout_error"));
    assert!(body_text.contains("CCR stream idle timeout on idle after 50ms"));
}
