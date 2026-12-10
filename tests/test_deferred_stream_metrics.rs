// SPDX-License-Identifier: AGPL-3.0-or-later
//! Integration tests for Phase 2B deferred stream settlement (`StreamCompletionHook`)
//! wired through `/v1/messages`.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use bytes::Bytes;
use futures::StreamExt;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_stream::wrappers::ReceiverStream;
use tower::ServiceExt;

use ccr_rust::circuit_breaker::{CircuitBreaker, CircuitBreakerConfig, CircuitStateKind};
use ccr_rust::config::Config;
use ccr_rust::router::{handle_messages, AppState, ThoughtSignatureCache};
use ccr_rust::stickiness::{ConversationMessageRef, StickySessionTracker};

fn skip_if_localhost_bind_unavailable(test_name: &str) -> bool {
    if std::net::TcpListener::bind("127.0.0.1:0").is_ok() {
        return false;
    }
    eprintln!("Skipping {test_name}: cannot bind localhost sockets in this environment");
    true
}

fn build_state(config: Config, failure_threshold: u32) -> AppState {
    AppState {
        config,
        ewma_tracker: Arc::new(ccr_rust::routing::EwmaTracker::new()),
        gp_router: None,
        transformer_registry: Arc::new(ccr_rust::transformer::TransformerRegistry::new()),
        active_streams: Arc::new(AtomicUsize::new(0)),
        max_streams: 0,
        ratelimit_tracker: Arc::new(ccr_rust::ratelimit::RateLimitTracker::new()),
        circuit_breaker: Arc::new(CircuitBreaker::with_config(CircuitBreakerConfig {
            failure_threshold,
            base_cooldown: Duration::from_secs(15),
            max_cooldown: Duration::from_secs(60),
            immediate_open_on_endpoint_auth: true,
        })),
        admission_tracker: Arc::new(ccr_rust::admission::AdmissionTracker::new()),
        retry_budget: Arc::new(ccr_rust::retry_budget::RetryBudget::new()),
        sticky_sessions: Arc::new(StickySessionTracker::new(Duration::from_secs(3600))),
        thought_signatures: Arc::new(ThoughtSignatureCache::new()),
        quota_tracker: Arc::new(ccr_rust::quota::QuotaTracker::new()),
        shutdown_timeout: 30,
        debug_capture: None,
    }
}

fn load_config(mock_url: &str, idle_timeout_ms: u64) -> Config {
    let config_json = json!({
        "Providers": [{
            "name": "mock",
            "api_base_url": mock_url,
            "api_key": "test-key",
            "models": ["m"]
        }],
        "Router": {
            "default": "mock,m",
            "tiers": ["mock,m"],
            "strictTierOrder": true,
            "stickySessions": { "enabled": true },
            "tierRetries": {
                "mock": {
                    "max_retries": 0,
                    "streamFirstEventTimeoutMs": 2000,
                    "streamIdleTimeoutMs": idle_timeout_ms
                }
            }
        },
        "API_TIMEOUT_MS": 5000
    });
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_vec(&config_json).unwrap()).unwrap();
    Config::from_file(config_path.to_str().unwrap()).unwrap()
}

fn sticky_key_for_hello() -> String {
    let system = json!("You are a helpful assistant.");
    let content = json!("hello");
    StickySessionTracker::conversation_key_from_parts(
        Some(&system),
        Some(&ConversationMessageRef {
            role: "user",
            content: &content,
            tool_call_id: None,
        }),
    )
    .expect("sticky conversation key")
}

async fn spawn_gated_openai_sse_server(
    tail_gate: Option<Arc<Notify>>,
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
                            "id": "chatcmpl-deferred",
                            "object": "chat.completion.chunk",
                            "created": 1730000000,
                            "model": "m",
                            "choices": [{
                                "index": 0,
                                "delta": {"role": "assistant", "content": "hi"},
                                "finish_reason": null
                            }]
                        })
                    );
                    if tx.send(Ok(Bytes::from(first))).await.is_err() {
                        upstream_closed.store(true, Ordering::SeqCst);
                        return;
                    }
                    match tail_gate {
                        Some(gate) => {
                            tokio::select! {
                                _ = gate.notified() => {}
                                _ = tx.closed() => {
                                    upstream_closed.store(true, Ordering::SeqCst);
                                    return;
                                }
                            }
                            let tail = format!(
                                "data: {}\n\ndata: [DONE]\n\n",
                                json!({
                                    "id": "chatcmpl-deferred",
                                    "object": "chat.completion.chunk",
                                    "created": 1730000000,
                                    "model": "m",
                                    "choices": [{
                                        "index": 0,
                                        "delta": {"content": " done"},
                                        "finish_reason": "stop"
                                    }]
                                })
                            );
                            let _ = tx.send(Ok(Bytes::from(tail))).await;
                        }
                        None => {
                            // Stall indefinitely until downstream disconnects or closes.
                            tx.closed().await;
                        }
                    }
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

async fn send_streaming_message(state: AppState) -> Response {
    let app = Router::new()
        .route("/v1/messages", post(handle_messages))
        .with_state(state);
    app.oneshot(
        Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "model": "claude-sonnet-4-6",
                    "system": "You are a helpful assistant.",
                    "stream": true,
                    "messages": [{"role": "user", "content": "hello"}],
                    "max_tokens": 32
                }))
                .unwrap(),
            ))
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cond()
}

#[tokio::test]
async fn clean_stream_defers_ewma_and_sticky_until_eof() {
    if skip_if_localhost_bind_unavailable("clean_stream_defers_ewma_and_sticky_until_eof") {
        return;
    }

    let tail_gate = Arc::new(Notify::new());
    let upstream_closed = Arc::new(AtomicBool::new(false));
    let mock_url = spawn_gated_openai_sse_server(Some(tail_gate.clone()), upstream_closed).await;
    let state = build_state(load_config(&mock_url, 2000), 1);
    let sticky_key = sticky_key_for_hello();

    let resp = send_streaming_message(state.clone()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body().into_data_stream();

    // Read until frame #1 ("hi") arrives downstream while the upstream pauses.
    let mut seen = String::new();
    while !seen.contains("\"hi\"") {
        let chunk = tokio::time::timeout(Duration::from_secs(2), body.next())
            .await
            .expect("timed out waiting for first SSE chunk")
            .expect("stream ended before first chunk")
            .expect("chunk read error");
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }

    // Mid-stream pause: EWMA and stickiness MUST NOT have settled on HTTP 200 headers.
    assert!(
        state.ewma_tracker.get_latency("mock").is_none(),
        "EWMA must remain unset while stream is still open"
    );
    assert!(
        state
            .sticky_sessions
            .preferred_provider(&sticky_key)
            .is_none(),
        "sticky session must not pin before stream EOF"
    );

    // Release tail -> [DONE] -> drain to EOF.
    tail_gate.notify_one();
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(2), body.next())
        .await
        .expect("timed out draining tail")
    {
        let bytes = chunk.expect("tail chunk error");
        seen.push_str(&String::from_utf8_lossy(&bytes));
    }
    assert!(
        seen.contains("message_stop"),
        "expected message_stop: {seen}"
    );

    assert!(
        wait_until(Duration::from_secs(1), || {
            state
                .ewma_tracker
                .get_latency("mock")
                .is_some_and(|(_, n)| n == 1)
                && state
                    .sticky_sessions
                    .preferred_provider(&sticky_key)
                    .as_deref()
                    == Some("mock")
        })
        .await,
        "clean stream EOF must settle EWMA (1 sample) and pin stickiness to mock"
    );
    assert_eq!(
        state.circuit_breaker.state_snapshot("mock,m"),
        CircuitStateKind::Closed
    );
}

#[tokio::test]
async fn mid_stream_idle_timeout_records_failure_and_does_not_pin_sticky() {
    if skip_if_localhost_bind_unavailable(
        "mid_stream_idle_timeout_records_failure_and_does_not_pin_sticky",
    ) {
        return;
    }

    let upstream_closed = Arc::new(AtomicBool::new(false));
    let mock_url = spawn_gated_openai_sse_server(None, upstream_closed).await;
    let state = build_state(load_config(&mock_url, 80), 1);
    let sticky_key = sticky_key_for_hello();

    let resp = send_streaming_message(state.clone()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = tokio::time::timeout(
        Duration::from_secs(2),
        axum::body::to_bytes(resp.into_body(), usize::MAX),
    )
    .await
    .expect("stream did not terminate after idle timeout")
    .expect("body read failed");
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("CCR stream idle timeout"), "body: {text}");

    assert!(
        wait_until(Duration::from_secs(1), || {
            state.ewma_tracker.consecutive_failures("mock") >= 1
                && state.circuit_breaker.state_snapshot("mock,m") == CircuitStateKind::Open
        })
        .await,
        "mid-stream idle timeout must record EWMA failure and open circuit breaker"
    );
    assert!(
        state
            .sticky_sessions
            .preferred_provider(&sticky_key)
            .is_none(),
        "failed stream must not pin sticky session"
    );
}

#[tokio::test]
async fn early_client_drop_does_not_trip_circuit_breaker_or_pin_sticky() {
    if skip_if_localhost_bind_unavailable(
        "early_client_drop_does_not_trip_circuit_breaker_or_pin_sticky",
    ) {
        return;
    }

    let tail_gate = Arc::new(Notify::new());
    let upstream_closed = Arc::new(AtomicBool::new(false));
    let mock_url = spawn_gated_openai_sse_server(Some(tail_gate), upstream_closed.clone()).await;
    let state = build_state(load_config(&mock_url, 2000), 1);
    let sticky_key = sticky_key_for_hello();

    let resp = send_streaming_message(state.clone()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body().into_data_stream();

    // Read frame #1 so the SSE producer task is actively running with the hook.
    let mut seen = String::new();
    while !seen.contains("\"hi\"") {
        let chunk = tokio::time::timeout(Duration::from_secs(2), body.next())
            .await
            .expect("timed out waiting for first SSE chunk")
            .expect("stream ended before first chunk")
            .expect("chunk read error");
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }

    // Client disconnects early before tail or EOF.
    drop(body);

    assert!(
        wait_until(Duration::from_secs(1), || upstream_closed
            .load(Ordering::SeqCst))
        .await,
        "upstream stream should observe disconnect"
    );
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert_eq!(
        state.circuit_breaker.state_snapshot("mock,m"),
        CircuitStateKind::Closed,
        "early client disconnect must not trip circuit breaker"
    );
    assert_eq!(state.ewma_tracker.consecutive_failures("mock"), 0);
    assert!(state.ewma_tracker.get_latency("mock").is_none());
    assert!(
        state
            .sticky_sessions
            .preferred_provider(&sticky_key)
            .is_none(),
        "early client disconnect must not pin sticky session"
    );
}
