// SPDX-License-Identifier: AGPL-3.0-or-later
//! Integration tests for Phase 2A semantic pre-commit gate and embedded
//! HTTP 200 error classification.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::Router;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn build_app_with_trackers(
    config: ccr_rust::config::Config,
) -> (
    Router,
    Arc<ccr_rust::ratelimit::RateLimitTracker>,
    Arc<ccr_rust::circuit_breaker::CircuitBreaker>,
) {
    let ewma_tracker = Arc::new(ccr_rust::routing::EwmaTracker::new());
    let transformer_registry = Arc::new(ccr_rust::transformer::TransformerRegistry::new());
    let active_streams = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ratelimit_tracker = Arc::new(ccr_rust::ratelimit::RateLimitTracker::new());
    let circuit_breaker = Arc::new(ccr_rust::circuit_breaker::CircuitBreaker::new());
    let state = ccr_rust::router::AppState {
        config,
        ewma_tracker,
        gp_router: None,
        transformer_registry,
        active_streams,
        max_streams: 512,
        ratelimit_tracker: ratelimit_tracker.clone(),
        circuit_breaker: circuit_breaker.clone(),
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
    let app = Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .with_state(state);
    (app, ratelimit_tracker, circuit_breaker)
}

fn build_app_with_tracker(
    config: ccr_rust::config::Config,
) -> (Router, Arc<ccr_rust::ratelimit::RateLimitTracker>) {
    let (app, ratelimit_tracker, _breaker) = build_app_with_trackers(config);
    (app, ratelimit_tracker)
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

async fn spawn_upstream_counted(
    app_builder: impl FnOnce(Arc<std::sync::atomic::AtomicUsize>) -> Router,
) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let url = spawn_upstream(app_builder(hits.clone())).await;
    (url, hits)
}

fn write_config(value: serde_json::Value) -> (tempfile::TempDir, ccr_rust::config::Config) {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    let cfg = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    (dir, cfg)
}

async fn anthropic_ping_message_start_then_error_response() -> axum::response::Response {
    let chunks = vec![
        "event: ping\ndata: {\"type\":\"ping\"}\n\n",
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_broken_tier0\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-broken\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
        "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n",
    ];
    let stream = futures::stream::unfold(chunks.into_iter(), |mut iter| async move {
        let next = iter.next()?;
        tokio::time::sleep(Duration::from_millis(5)).await;
        Some((Ok::<_, std::io::Error>(bytes::Bytes::from(next)), iter))
    });
    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

async fn openai_role_only_then_rate_limit_response() -> axum::response::Response {
    let chunks = vec![
        "data: {\"id\":\"chatcmpl-broken\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m0\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n",
        "data: {\"error\":{\"code\":\"1302\",\"message\":\"High concurrency rate limit exceeded\"}}\n\n",
    ];
    let stream = futures::stream::unfold(chunks.into_iter(), |mut iter| async move {
        let next = iter.next()?;
        tokio::time::sleep(Duration::from_millis(5)).await;
        Some((Ok::<_, std::io::Error>(bytes::Bytes::from(next)), iter))
    });
    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

async fn empty_sse_response() -> axum::response::Response {
    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::empty())
        .unwrap()
}

async fn slowloris_ping_response() -> axum::response::Response {
    // Stream pings indefinitely until the client drops the connection so only
    // the unbroken stream_first_event_timeout_ms deadline can trigger failover.
    let stream = futures::stream::unfold((), |()| async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        Some((
            Ok::<_, std::io::Error>(bytes::Bytes::from(
                "event: ping\ndata: {\"type\":\"ping\"}\n\n",
            )),
            (),
        ))
    });
    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

#[tokio::test]
async fn anthropic_ping_message_start_then_error_fails_over_transparently() {
    if skip_if_localhost_bind_unavailable(
        "anthropic_ping_message_start_then_error_fails_over_transparently",
    ) {
        return;
    }

    let (tier0_url, tier0_hits) = spawn_upstream_counted(|hits| {
        Router::new().route(
            "/messages",
            post(move || {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                anthropic_ping_message_start_then_error_response()
            }),
        )
    })
    .await;
    let tier1_server = MockServer::start().await;

    let tier1_sse = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_tier1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-ok\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello from tier1\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":4}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );

    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(tier1_sse),
        )
        .expect(1)
        .mount(&tier1_server)
        .await;

    let (_dir, cfg) = write_config(json!({
        "Providers": [
            {
                "name": "p0",
                "api_base_url": tier0_url,
                "api_key": "k0",
                "models": ["m0"],
                "protocol": "anthropic",
                "tier_name": "tier0"
            },
            {
                "name": "p1",
                "api_base_url": tier1_server.uri(),
                "api_key": "k1",
                "models": ["m1"],
                "protocol": "anthropic",
                "tier_name": "tier1"
            }
        ],
        "Router": {
            "default": "p0,m0",
            "strictTierOrder": true,
            "tiers": ["p0,m0", "p1,m1"],
            "tierRetries": {
                "tier0": { "max_retries": 0 },
                "tier1": { "max_retries": 0 }
            }
        },
        "API_TIMEOUT_MS": 5000
    }));

    let (app, _tracker) = build_app_with_tracker(cfg);
    let body = json!({
        "model": "auto",
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 64,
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
    assert_eq!(tier0_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        resp.headers()
            .get("x-ccr-tier")
            .and_then(|v| v.to_str().ok()),
        Some("tier1")
    );
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("hello from tier1"), "unexpected body: {text}");
    assert!(
        !text.contains("msg_broken_tier0") && !text.contains("Overloaded"),
        "client must never observe tier0 preamble or error: {text}"
    );
}

#[tokio::test]
async fn openai_role_only_then_embedded_ratelimit_fails_over_and_sets_cooldown() {
    if skip_if_localhost_bind_unavailable(
        "openai_role_only_then_embedded_ratelimit_fails_over_and_sets_cooldown",
    ) {
        return;
    }

    let (tier0_url, tier0_hits) = spawn_upstream_counted(|hits| {
        Router::new().route(
            "/chat/completions",
            post(move || {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                openai_role_only_then_rate_limit_response()
            }),
        )
    })
    .await;
    let tier1_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(concat!(
                    "data: {\"id\":\"chatcmpl-tier1\",\"object\":\"chat.completion.chunk\",\"created\":1234567890,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"recovered on tier1\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"chatcmpl-tier1\",\"object\":\"chat.completion.chunk\",\"created\":1234567890,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                )),
        )
        .expect(1)
        .mount(&tier1_server)
        .await;

    let (_dir, cfg) = write_config(json!({
        "Providers": [
            {
                "name": "zai",
                "api_base_url": tier0_url,
                "api_key": "k0",
                "models": ["glm-5.1"],
                "tier_name": "tier0"
            },
            {
                "name": "wafer",
                "api_base_url": tier1_server.uri(),
                "api_key": "k1",
                "models": ["m1"],
                "tier_name": "tier1"
            }
        ],
        "Router": {
            "default": "zai,glm-5.1",
            "strictTierOrder": true,
            "tiers": ["zai,glm-5.1", "wafer,m1"],
            "tierRetries": {
                "tier0": { "max_retries": 0 },
                "tier1": { "max_retries": 0 }
            }
        },
        "API_TIMEOUT_MS": 5000
    }));

    let (app, ratelimit_tracker) = build_app_with_tracker(cfg);
    let body = json!({
        "model": "auto",
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 64,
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
    assert_eq!(tier0_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("recovered on tier1"),
        "unexpected body: {text}"
    );
    assert!(
        !text.contains("chatcmpl-broken") && !text.contains("1302"),
        "client must never see tier0 chunks: {text}"
    );
    assert!(
        ratelimit_tracker.has_backoff("zai,glm-5.1"),
        "embedded 200 rate limit must put tier0 route into RateLimitTracker cooldown"
    );
    assert!(ratelimit_tracker.should_skip_tier("zai,glm-5.1", true));
}

#[tokio::test]
async fn empty_200_sse_stream_fails_over_to_next_tier() {
    if skip_if_localhost_bind_unavailable("empty_200_sse_stream_fails_over_to_next_tier") {
        return;
    }

    let (tier0_url, tier0_hits) = spawn_upstream_counted(|hits| {
        Router::new().route(
            "/chat/completions",
            post(move || {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                empty_sse_response()
            }),
        )
    })
    .await;
    let tier1_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(concat!(
                    "data: {\"id\":\"chatcmpl-tier1\",\"object\":\"chat.completion.chunk\",\"created\":1234567890,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"served after empty eof\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"chatcmpl-tier1\",\"object\":\"chat.completion.chunk\",\"created\":1234567890,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                )),
        )
        .expect(1)
        .mount(&tier1_server)
        .await;

    let (_dir, cfg) = write_config(json!({
        "Providers": [
            {
                "name": "empty",
                "api_base_url": tier0_url,
                "api_key": "k0",
                "models": ["m0"],
                "tier_name": "tier0"
            },
            {
                "name": "backup",
                "api_base_url": tier1_server.uri(),
                "api_key": "k1",
                "models": ["m1"],
                "tier_name": "tier1"
            }
        ],
        "Router": {
            "default": "empty,m0",
            "strictTierOrder": true,
            "tiers": ["empty,m0", "backup,m1"],
            "tierRetries": {
                "tier0": { "max_retries": 0 },
                "tier1": { "max_retries": 0 }
            }
        },
        "API_TIMEOUT_MS": 5000
    }));

    let (app, _tracker) = build_app_with_tracker(cfg);
    let body = json!({
        "model": "auto",
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 64,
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
    assert_eq!(tier0_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("served after empty eof"),
        "unexpected body: {text}"
    );
}

#[tokio::test]
async fn slowloris_ping_frames_exceeding_timeout_fail_over_without_resetting_deadline() {
    if skip_if_localhost_bind_unavailable(
        "slowloris_ping_frames_exceeding_timeout_fail_over_without_resetting_deadline",
    ) {
        return;
    }

    let (tier0_url, tier0_hits) = spawn_upstream_counted(|hits| {
        Router::new().route(
            "/messages",
            post(move || {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                slowloris_ping_response()
            }),
        )
    })
    .await;
    let tier1_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_fast\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"m1\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"tier1 after ping timeout\"}}\n\n",
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                )),
        )
        .expect(1)
        .mount(&tier1_server)
        .await;

    let (_dir, cfg) = write_config(json!({
        "Providers": [
            {
                "name": "slowping",
                "api_base_url": tier0_url,
                "api_key": "k0",
                "models": ["m0"],
                "protocol": "anthropic",
                "tier_name": "tier0"
            },
            {
                "name": "fast",
                "api_base_url": tier1_server.uri(),
                "api_key": "k1",
                "models": ["m1"],
                "protocol": "anthropic",
                "tier_name": "tier1"
            }
        ],
        "Router": {
            "default": "slowping,m0",
            "strictTierOrder": true,
            "tiers": ["slowping,m0", "fast,m1"],
            "tierRetries": {
                "tier0": {
                    "max_retries": 0,
                    "stream_first_event_timeout_ms": 80,
                    "stream_idle_timeout_ms": 1000
                },
                "tier1": { "max_retries": 0 }
            }
        },
        "API_TIMEOUT_MS": 5000
    }));

    let (app, _tracker) = build_app_with_tracker(cfg);
    let body = json!({
        "model": "auto",
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 64,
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
    assert_eq!(tier0_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        resp.headers()
            .get("x-ccr-tier")
            .and_then(|v| v.to_str().ok()),
        Some("tier1")
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(70) && elapsed < Duration::from_secs(2),
        "repeated pings must not reset 80ms first-event deadline (elapsed={elapsed:?})"
    );
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("tier1 after ping timeout"),
        "unexpected body: {text}"
    );
    assert!(
        !text.contains("\"type\":\"ping\""),
        "slowloris pings must not leak into client response: {text}"
    );
}

async fn run_anthropic_stream_failover_case(
    tier0_sse: &'static str,
    tier1_text: &'static str,
) -> (StatusCode, Option<String>, String, usize) {
    let (tier0_url, tier0_hits) = spawn_upstream_counted(move |hits| {
        Router::new().route(
            "/messages",
            post(move || {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    axum::response::Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(tier0_sse))
                        .unwrap()
                }
            }),
        )
    })
    .await;
    let tier1_server = MockServer::start().await;
    let tier1_sse = format!(
        concat!(
            "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_tier1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"m1\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{{\"input_tokens\":5,\"output_tokens\":0}}}}}}\n\n",
            "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n",
            "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{}\"}}}}\n\n",
            "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n",
            "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\",\"stop_sequence\":null}},\"usage\":{{\"output_tokens\":4}}}}\n\n",
            "event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
        ),
        tier1_text
    );
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(tier1_sse),
        )
        .expect(1)
        .mount(&tier1_server)
        .await;

    let (_dir, cfg) = write_config(json!({
        "Providers": [
            {
                "name": "p0",
                "api_base_url": tier0_url,
                "api_key": "k0",
                "models": ["m0"],
                "protocol": "anthropic",
                "tier_name": "tier0"
            },
            {
                "name": "p1",
                "api_base_url": tier1_server.uri(),
                "api_key": "k1",
                "models": ["m1"],
                "protocol": "anthropic",
                "tier_name": "tier1"
            }
        ],
        "Router": {
            "default": "p0,m0",
            "strictTierOrder": true,
            "tiers": ["p0,m0", "p1,m1"],
            "tierRetries": {
                "tier0": { "max_retries": 0 },
                "tier1": { "max_retries": 0 }
            }
        },
        "API_TIMEOUT_MS": 5000
    }));

    let (app, _tracker) = build_app_with_tracker(cfg);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "auto",
                        "messages": [{"role": "user", "content": "hi"}],
                        "max_tokens": 64,
                        "stream": true
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    let status = resp.status();
    let tier_hdr = resp
        .headers()
        .get("x-ccr-tier")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        tier_hdr,
        String::from_utf8_lossy(&bytes).into_owned(),
        tier0_hits.load(std::sync::atomic::Ordering::SeqCst),
    )
}

#[tokio::test]
async fn anthropic_preamble_only_eof_fails_over_to_tier1() {
    if skip_if_localhost_bind_unavailable("anthropic_preamble_only_eof_fails_over_to_tier1") {
        return;
    }
    let tier0_sse = concat!(
        "event: ping\ndata: {\"type\":\"ping\"}\n\n",
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_preamble_only\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"m0\",\"stop_reason\":null,\"stop_sequence\":null}}\n\n",
    );
    let (status, tier_hdr, body, hits) =
        run_anthropic_stream_failover_case(tier0_sse, "tier1 after preamble eof").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hits, 1);
    assert_eq!(tier_hdr.as_deref(), Some("tier1"));
    assert!(body.contains("tier1 after preamble eof"), "body: {body}");
    assert!(
        !body.contains("msg_preamble_only"),
        "tier0 preamble leaked: {body}"
    );
}

#[tokio::test]
async fn split_truncated_frame_at_eof_fails_over_to_tier1() {
    if skip_if_localhost_bind_unavailable("split_truncated_frame_at_eof_fails_over_to_tier1") {
        return;
    }
    let tier0_sse =
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_cut";
    let (status, tier_hdr, body, hits) =
        run_anthropic_stream_failover_case(tier0_sse, "tier1 after truncated eof").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hits, 1);
    assert_eq!(tier_hdr.as_deref(), Some("tier1"));
    assert!(body.contains("tier1 after truncated eof"), "body: {body}");
    assert!(!body.contains("msg_cut"), "truncated frame leaked: {body}");
}

#[tokio::test]
async fn anthropic_empty_content_block_start_then_error_fails_over_to_tier1() {
    if skip_if_localhost_bind_unavailable(
        "anthropic_empty_content_block_start_then_error_fails_over_to_tier1",
    ) {
        return;
    }
    let tier0_sse = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_empty_block\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"m0\",\"stop_reason\":null,\"stop_sequence\":null}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded after block start\"}}\n\n",
    );
    let (status, tier_hdr, body, hits) =
        run_anthropic_stream_failover_case(tier0_sse, "tier1 after empty block start error").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hits, 1);
    assert_eq!(tier_hdr.as_deref(), Some("tier1"));
    assert!(
        body.contains("tier1 after empty block start error"),
        "body: {body}"
    );
    assert!(
        !body.contains("msg_empty_block") && !body.contains("Overloaded after block start"),
        "tier0 preamble/error leaked: {body}"
    );
}

async fn run_non_streaming_embedded_200_case(
    tier0_error_body: serde_json::Value,
    tier0_max_retries: u32,
    tier1_text: &'static str,
) -> (
    StatusCode,
    Option<String>,
    String,
    usize,
    Arc<ccr_rust::ratelimit::RateLimitTracker>,
    Arc<ccr_rust::circuit_breaker::CircuitBreaker>,
) {
    let (tier0_url, tier0_hits) = spawn_upstream_counted(move |hits| {
        Router::new().route(
            "/chat/completions",
            post(move || {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = tier0_error_body.clone();
                async move { (StatusCode::OK, axum::Json(body)) }
            }),
        )
    })
    .await;
    let tier1_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-tier1",
            "object": "chat.completion",
            "created": 1234567890,
            "model": "m1",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": tier1_text},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 5, "completion_tokens": 4}
        })))
        .expect(1)
        .mount(&tier1_server)
        .await;

    let (_dir, cfg) = write_config(json!({
        "Providers": [
            {
                "name": "p0",
                "api_base_url": tier0_url,
                "api_key": "k0",
                "models": ["m0"],
                "tier_name": "tier0"
            },
            {
                "name": "p1",
                "api_base_url": tier1_server.uri(),
                "api_key": "k1",
                "models": ["m1"],
                "tier_name": "tier1"
            }
        ],
        "Router": {
            "default": "p0,m0",
            "strictTierOrder": true,
            "tiers": ["p0,m0", "p1,m1"],
            "tierRetries": {
                "tier0": { "max_retries": tier0_max_retries, "base_delay_ms": 1, "max_delay_ms": 2 },
                "tier1": { "max_retries": 0 }
            }
        },
        "API_TIMEOUT_MS": 5000
    }));

    let (app, tracker, breaker) = build_app_with_trackers(cfg);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "auto",
                        "messages": [{"role": "user", "content": "hi"}],
                        "max_tokens": 64,
                        "stream": false
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    let status = resp.status();
    let tier_hdr = resp
        .headers()
        .get("x-ccr-tier")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        tier_hdr,
        String::from_utf8_lossy(&bytes).into_owned(),
        tier0_hits.load(std::sync::atomic::Ordering::SeqCst),
        tracker,
        breaker,
    )
}

#[tokio::test]
async fn non_streaming_embedded_200_ratelimit_cascades_and_records_backoff_without_tripping_breaker(
) {
    if skip_if_localhost_bind_unavailable(
        "non_streaming_embedded_200_ratelimit_cascades_and_records_backoff_without_tripping_breaker",
    ) {
        return;
    }
    let (status, tier_hdr, body, hits, tracker, breaker) = run_non_streaming_embedded_200_case(
        json!({"error": {"type": "rate_limit_error", "code": "429", "message": "Rate limit exceeded"}}),
        2,
        "tier1 after non-streaming ratelimit",
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(hits, 1, "RateLimited must break without same-tier retry");
    assert_eq!(tier_hdr.as_deref(), Some("tier1"));
    assert!(
        body.contains("tier1 after non-streaming ratelimit"),
        "body: {body}"
    );
    assert!(
        tracker.has_backoff("p0,m0"),
        "embedded 200 rate limit must record RateLimitTracker backoff"
    );
    assert!(
        !breaker.is_open("p0,m0")
            && breaker.state_snapshot("p0,m0")
                == ccr_rust::circuit_breaker::CircuitStateKind::Closed,
        "RateLimited must not trip circuit breaker"
    );
}

#[tokio::test]
async fn non_streaming_embedded_200_rejected_fails_over_without_same_tier_retry() {
    if skip_if_localhost_bind_unavailable(
        "non_streaming_embedded_200_rejected_fails_over_without_same_tier_retry",
    ) {
        return;
    }
    let (status, tier_hdr, body, hits, tracker, breaker) = run_non_streaming_embedded_200_case(
        json!({"error": {"type": "authentication_error", "code": "401", "message": "Invalid API key"}}),
        2,
        "tier1 after non-streaming rejected",
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        hits, 1,
        "Rejected must fail over without same-tier retry even when max_retries > 0"
    );
    assert_eq!(tier_hdr.as_deref(), Some("tier1"));
    assert!(
        body.contains("tier1 after non-streaming rejected"),
        "body: {body}"
    );
    assert!(!tracker.has_backoff("p0,m0"));
    // 401 maps to EndpointAuthOrMissing, opening tier0 immediately on first rejection.
    assert!(breaker.is_open("p0,m0"));
}

#[tokio::test]
async fn non_streaming_embedded_200_other_cascades_to_tier1() {
    if skip_if_localhost_bind_unavailable("non_streaming_embedded_200_other_cascades_to_tier1") {
        return;
    }
    let (status, tier_hdr, body, hits, tracker, _breaker) = run_non_streaming_embedded_200_case(
        json!({"error": {"type": "server_error", "code": "500", "message": "Internal failure"}}),
        0,
        "tier1 after non-streaming other",
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(hits, 1);
    assert_eq!(tier_hdr.as_deref(), Some("tier1"));
    assert!(
        body.contains("tier1 after non-streaming other"),
        "body: {body}"
    );
    assert!(!tracker.has_backoff("p0,m0"));
}
