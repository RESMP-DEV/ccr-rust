// SPDX-License-Identifier: AGPL-3.0-or-later
//! Integration tests for stream and active-request guard lifetimes across
//! `/v1/messages`, `/v1/chat/completions`, and `/v1/responses`.

use std::sync::atomic::{AtomicBool, Ordering};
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
use tokio::sync::{Mutex, Notify};
use tokio::time::{sleep, timeout};
use tokio_stream::wrappers::ReceiverStream;
use tower::ServiceExt;

use ccr_rust::config::Config;
use ccr_rust::metrics::{get_active_requests, get_active_streams};
use ccr_rust::router::{
    handle_chat_completions, handle_messages, handle_responses, AppState, ThoughtSignatureCache,
};

static STREAM_GUARD_TEST_LOCK: Mutex<()> = Mutex::const_new(());

fn skip_if_localhost_bind_unavailable(test_name: &str) -> bool {
    if std::net::TcpListener::bind("127.0.0.1:0").is_ok() {
        return false;
    }
    eprintln!("Skipping {test_name}: cannot bind localhost sockets in this environment");
    true
}

fn build_test_state(config: Config) -> AppState {
    AppState {
        config,
        ewma_tracker: Arc::new(ccr_rust::routing::EwmaTracker::new()),
        gp_router: None,
        transformer_registry: Arc::new(ccr_rust::transformer::TransformerRegistry::new()),
        active_streams: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        max_streams: 0,
        ratelimit_tracker: Arc::new(ccr_rust::ratelimit::RateLimitTracker::new()),
        circuit_breaker: Arc::new(ccr_rust::circuit_breaker::CircuitBreaker::new()),
        admission_tracker: Arc::new(ccr_rust::admission::AdmissionTracker::new()),
        retry_budget: Arc::new(ccr_rust::retry_budget::RetryBudget::new()),
        sticky_sessions: Arc::new(ccr_rust::stickiness::StickySessionTracker::new(
            Duration::from_secs(3600),
        )),
        thought_signatures: Arc::new(ThoughtSignatureCache::new()),
        quota_tracker: Arc::new(ccr_rust::quota::QuotaTracker::new()),
        shutdown_timeout: 30,
        debug_capture: None,
    }
}

fn build_app(state: AppState) -> Router {
    Router::new()
        .route("/v1/messages", post(handle_messages))
        .route("/v1/chat/completions", post(handle_chat_completions))
        .route("/v1/responses", post(handle_responses))
        .with_state(state)
}

async fn start_router_server(state: AppState) -> String {
    let app = build_app(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn load_test_config(mock_url: &str, protocol: &str) -> Config {
    let mut provider = json!({
        "name": "mock",
        "api_base_url": mock_url,
        "api_key": "test-key",
        "models": ["test-model"]
    });
    if protocol == "anthropic" {
        provider["protocol"] = json!("anthropic");
        provider["anthropic_version"] = json!("2023-06-01");
    }
    let config_json = json!({
        "Providers": [provider],
        "Router": {
            "default": "mock,test-model"
        },
        "API_TIMEOUT_MS": 5000
    });
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(
        &config_path,
        serde_json::to_string_pretty(&config_json).unwrap(),
    )
    .unwrap();
    Config::from_file(config_path.to_str().unwrap()).unwrap()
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
                            "id": "chatcmpl-guard",
                            "object": "chat.completion.chunk",
                            "created": 1730000000,
                            "model": "test-model",
                            "choices": [{
                                "index": 0,
                                "delta": {"role": "assistant", "content": "hello"},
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
                            "id": "chatcmpl-guard",
                            "object": "chat.completion.chunk",
                            "created": 1730000000,
                            "model": "test-model",
                            "choices": [{
                                "index": 0,
                                "delta": {"content": " world"},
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

async fn start_gated_anthropic_sse_server(
    tail_gate: Arc<Notify>,
    upstream_closed: Arc<AtomicBool>,
) -> String {
    let app = Router::new().route(
        "/messages",
        post(move || {
            let tail_gate = tail_gate.clone();
            let upstream_closed = upstream_closed.clone();
            async move {
                let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                tokio::spawn(async move {
                    let start_event = format!(
                        "event: message_start\ndata: {}\n\nevent: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\n",
                        json!({
                            "type": "message_start",
                            "message": {
                                "id": "msg_guard",
                                "type": "message",
                                "role": "assistant",
                                "content": [],
                                "model": "test-model",
                                "stop_reason": null,
                                "usage": {"input_tokens": 5, "output_tokens": 0}
                            }
                        }),
                        json!({
                            "type": "content_block_start",
                            "index": 0,
                            "content_block": {"type": "text", "text": ""}
                        }),
                        json!({
                            "type": "content_block_delta",
                            "index": 0,
                            "delta": {"type": "text_delta", "text": "hello"}
                        })
                    );
                    if tx.send(Ok(Bytes::from(start_event))).await.is_err() {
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
                        "event: content_block_stop\ndata: {}\n\nevent: message_delta\ndata: {}\n\nevent: message_stop\ndata: {}\n\n",
                        json!({"type": "content_block_stop", "index": 0}),
                        json!({
                            "type": "message_delta",
                            "delta": {"stop_reason": "end_turn"},
                            "usage": {"output_tokens": 2}
                        }),
                        json!({"type": "message_stop"})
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

async fn wait_for_guards_to_settle(state: &AppState, req_baseline: f64, stream_baseline: f64) {
    timeout(Duration::from_secs(2), async {
        loop {
            if get_active_requests() == req_baseline
                && get_active_streams() == stream_baseline
                && state.active_streams.load(Ordering::Relaxed) == 0
                && state.retry_budget.active_requests() == 0
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for active stream and request guards to drop");
}

async fn wait_for_mid_stream_guards(state: &AppState, req_baseline: f64, stream_baseline: f64) {
    timeout(Duration::from_secs(2), async {
        loop {
            if get_active_requests() >= req_baseline + 1.0
                && get_active_streams() >= stream_baseline + 1.0
                && state.active_streams.load(Ordering::Relaxed) >= 1
                && state.retry_budget.active_requests() >= 1
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timed out waiting for mid-stream guards to engage");
}

#[tokio::test]
async fn responses_stream_holds_guards_mid_stream_with_single_stream_count() {
    if skip_if_localhost_bind_unavailable(
        "responses_stream_holds_guards_mid_stream_with_single_stream_count",
    ) {
        return;
    }
    let _lock = STREAM_GUARD_TEST_LOCK.lock().await;
    let req_baseline = get_active_requests();
    let stream_baseline = get_active_streams();

    let tail_gate = Arc::new(Notify::new());
    let upstream_closed = Arc::new(AtomicBool::new(false));
    let mock_url = start_gated_openai_sse_server(tail_gate.clone(), upstream_closed.clone()).await;
    let state = build_test_state(load_test_config(&mock_url, "openai"));
    let router_url = start_router_server(state.clone()).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{router_url}/v1/responses"))
        .json(&json!({
            "model": "mock,test-model",
            "input": "hello",
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let mut body_stream = resp.bytes_stream();
    let first_chunk = timeout(Duration::from_secs(2), body_stream.next())
        .await
        .expect("first SSE chunk")
        .expect("stream item")
        .expect("bytes");
    assert!(!first_chunk.is_empty());

    wait_for_mid_stream_guards(&state, req_baseline, stream_baseline).await;
    assert_eq!(get_active_requests(), req_baseline + 1.0);
    assert_eq!(
        get_active_streams(),
        stream_baseline + 1.0,
        "/v1/responses stream must count as exactly 1 active stream, not 2"
    );
    assert_eq!(state.active_streams.load(Ordering::Relaxed), 1);
    assert_eq!(state.retry_budget.active_requests(), 1);

    tail_gate.notify_one();
    let mut full_body = String::from_utf8_lossy(&first_chunk).to_string();
    while let Some(chunk) = timeout(Duration::from_secs(2), body_stream.next())
        .await
        .expect("stream tail chunk")
    {
        let bytes = chunk.unwrap();
        full_body.push_str(&String::from_utf8_lossy(&bytes));
    }
    assert!(full_body.contains("response.completed"));

    wait_for_guards_to_settle(&state, req_baseline, stream_baseline).await;
    assert!(upstream_closed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn responses_stream_early_client_drop_cancels_upstream_and_guards() {
    if skip_if_localhost_bind_unavailable(
        "responses_stream_early_client_drop_cancels_upstream_and_guards",
    ) {
        return;
    }
    let _lock = STREAM_GUARD_TEST_LOCK.lock().await;
    let req_baseline = get_active_requests();
    let stream_baseline = get_active_streams();

    let tail_gate = Arc::new(Notify::new());
    let upstream_closed = Arc::new(AtomicBool::new(false));
    let mock_url = start_gated_openai_sse_server(tail_gate.clone(), upstream_closed.clone()).await;
    let state = build_test_state(load_test_config(&mock_url, "openai"));
    let router_url = start_router_server(state.clone()).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{router_url}/v1/responses"))
        .json(&json!({
            "model": "mock,test-model",
            "input": "hello",
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let mut body_stream = resp.bytes_stream();
    let first_chunk = timeout(Duration::from_secs(2), body_stream.next())
        .await
        .expect("first SSE chunk")
        .expect("stream item")
        .expect("bytes");
    assert!(!first_chunk.is_empty());

    wait_for_mid_stream_guards(&state, req_baseline, stream_baseline).await;
    assert_eq!(get_active_streams(), stream_baseline + 1.0);
    assert_eq!(state.active_streams.load(Ordering::Relaxed), 1);
    assert_eq!(state.retry_budget.active_requests(), 1);

    drop(body_stream);
    wait_for_guards_to_settle(&state, req_baseline, stream_baseline).await;
    timeout(Duration::from_secs(2), async {
        while !upstream_closed.load(Ordering::SeqCst) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("upstream producer should abort on /v1/responses client drop");
}

#[tokio::test]
async fn chat_completions_stream_clean_completion_and_early_client_drop() {
    if skip_if_localhost_bind_unavailable(
        "chat_completions_stream_clean_completion_and_early_client_drop",
    ) {
        return;
    }
    let _lock = STREAM_GUARD_TEST_LOCK.lock().await;
    let req_baseline = get_active_requests();
    let stream_baseline = get_active_streams();

    // 1) Clean completion
    {
        let tail_gate = Arc::new(Notify::new());
        let upstream_closed = Arc::new(AtomicBool::new(false));
        let mock_url =
            start_gated_openai_sse_server(tail_gate.clone(), upstream_closed.clone()).await;
        let state = build_test_state(load_test_config(&mock_url, "openai"));
        let router_url = start_router_server(state.clone()).await;

        let client = reqwest::Client::new();
        let resp = client
            .post(format!("{router_url}/v1/chat/completions"))
            .json(&json!({
                "model": "mock,test-model",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let mut body_stream = resp.bytes_stream();
        let first_chunk = timeout(Duration::from_secs(2), body_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!first_chunk.is_empty());

        wait_for_mid_stream_guards(&state, req_baseline, stream_baseline).await;
        assert_eq!(get_active_requests(), req_baseline + 1.0);
        assert_eq!(
            get_active_streams(),
            stream_baseline + 1.0,
            "/v1/chat/completions stream must count as exactly 1 active stream, not 2"
        );
        assert_eq!(state.active_streams.load(Ordering::Relaxed), 1);
        assert_eq!(state.retry_budget.active_requests(), 1);

        tail_gate.notify_one();
        let mut full_body = String::from_utf8_lossy(&first_chunk).to_string();
        while let Some(chunk) = timeout(Duration::from_secs(2), body_stream.next())
            .await
            .unwrap()
        {
            full_body.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
        }
        assert!(full_body.contains("data: [DONE]"));
        wait_for_guards_to_settle(&state, req_baseline, stream_baseline).await;
        assert!(upstream_closed.load(Ordering::SeqCst));
    }

    // 2) Early client disconnect while upstream is paused mid-stream
    {
        let tail_gate = Arc::new(Notify::new());
        let upstream_closed = Arc::new(AtomicBool::new(false));
        let mock_url =
            start_gated_openai_sse_server(tail_gate.clone(), upstream_closed.clone()).await;
        let state = build_test_state(load_test_config(&mock_url, "openai"));
        let router_url = start_router_server(state.clone()).await;

        let client = reqwest::Client::new();
        let resp = client
            .post(format!("{router_url}/v1/chat/completions"))
            .json(&json!({
                "model": "mock,test-model",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let mut body_stream = resp.bytes_stream();
        let _ = timeout(Duration::from_secs(2), body_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        wait_for_mid_stream_guards(&state, req_baseline, stream_baseline).await;
        assert_eq!(get_active_streams(), stream_baseline + 1.0);
        assert_eq!(state.active_streams.load(Ordering::Relaxed), 1);
        assert_eq!(state.retry_budget.active_requests(), 1);

        drop(body_stream);
        wait_for_guards_to_settle(&state, req_baseline, stream_baseline).await;
        timeout(Duration::from_secs(2), async {
            while !upstream_closed.load(Ordering::SeqCst) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("upstream producer should abort on client drop");
    }
}

#[tokio::test]
async fn messages_stream_clean_completion_and_early_client_drop() {
    if skip_if_localhost_bind_unavailable("messages_stream_clean_completion_and_early_client_drop")
    {
        return;
    }
    let _lock = STREAM_GUARD_TEST_LOCK.lock().await;
    let req_baseline = get_active_requests();
    let stream_baseline = get_active_streams();

    // 1) Clean completion
    {
        let tail_gate = Arc::new(Notify::new());
        let upstream_closed = Arc::new(AtomicBool::new(false));
        let mock_url =
            start_gated_anthropic_sse_server(tail_gate.clone(), upstream_closed.clone()).await;
        let state = build_test_state(load_test_config(&mock_url, "anthropic"));
        let router_url = start_router_server(state.clone()).await;

        let client = reqwest::Client::new();
        let resp = client
            .post(format!("{router_url}/v1/messages"))
            .json(&json!({
                "model": "mock,test-model",
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let mut body_stream = resp.bytes_stream();
        let first_chunk = timeout(Duration::from_secs(2), body_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!first_chunk.is_empty());

        wait_for_mid_stream_guards(&state, req_baseline, stream_baseline).await;
        assert_eq!(get_active_requests(), req_baseline + 1.0);
        assert_eq!(get_active_streams(), stream_baseline + 1.0);
        assert_eq!(state.active_streams.load(Ordering::Relaxed), 1);
        assert_eq!(state.retry_budget.active_requests(), 1);

        tail_gate.notify_one();
        let mut full_body = String::from_utf8_lossy(&first_chunk).to_string();
        while let Some(chunk) = timeout(Duration::from_secs(2), body_stream.next())
            .await
            .unwrap()
        {
            full_body.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
        }
        assert!(full_body.contains("message_stop"));
        wait_for_guards_to_settle(&state, req_baseline, stream_baseline).await;
        assert!(upstream_closed.load(Ordering::SeqCst));
    }

    // 2) Early client disconnect while upstream is paused mid-stream
    {
        let tail_gate = Arc::new(Notify::new());
        let upstream_closed = Arc::new(AtomicBool::new(false));
        let mock_url =
            start_gated_anthropic_sse_server(tail_gate.clone(), upstream_closed.clone()).await;
        let state = build_test_state(load_test_config(&mock_url, "anthropic"));
        let router_url = start_router_server(state.clone()).await;

        let client = reqwest::Client::new();
        let resp = client
            .post(format!("{router_url}/v1/messages"))
            .json(&json!({
                "model": "mock,test-model",
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let mut body_stream = resp.bytes_stream();
        let _ = timeout(Duration::from_secs(2), body_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        wait_for_mid_stream_guards(&state, req_baseline, stream_baseline).await;
        assert_eq!(get_active_requests(), req_baseline + 1.0);
        assert_eq!(get_active_streams(), stream_baseline + 1.0);
        assert_eq!(state.active_streams.load(Ordering::Relaxed), 1);
        assert_eq!(state.retry_budget.active_requests(), 1);

        drop(body_stream);
        wait_for_guards_to_settle(&state, req_baseline, stream_baseline).await;
        timeout(Duration::from_secs(2), async {
            while !upstream_closed.load(Ordering::SeqCst) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("upstream producer should abort on client drop");
    }
}

#[tokio::test]
async fn non_streaming_response_drops_active_request_guard_synchronously() {
    if skip_if_localhost_bind_unavailable(
        "non_streaming_response_drops_active_request_guard_synchronously",
    ) {
        return;
    }
    let _lock = STREAM_GUARD_TEST_LOCK.lock().await;
    let req_baseline = get_active_requests();
    let stream_baseline = get_active_streams();

    let app_mock = Router::new().route(
        "/messages",
        post(|| async move {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "id": "msg_sync",
                        "type": "message",
                        "role": "assistant",
                        "model": "test-model",
                        "content": [{"type": "text", "text": "done"}],
                        "stop_reason": "end_turn",
                        "usage": {"input_tokens": 5, "output_tokens": 1}
                    })
                    .to_string(),
                ))
                .unwrap()
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app_mock).await;
    });

    let state = build_test_state(load_test_config(&format!("http://{addr}"), "anthropic"));
    let app = build_app(state.clone());

    let req = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "model": "mock,test-model",
                "max_tokens": 32,
                "messages": [{"role": "user", "content": "hi"}],
                "stream": false
            })
            .to_string(),
        ))
        .unwrap();

    // Hold the returned Response without reading its body yet: non-streaming
    // responses must already have dropped ActiveRequestGuard synchronously.
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(get_active_requests(), req_baseline);
    assert_eq!(get_active_streams(), stream_baseline);
    assert_eq!(state.active_streams.load(Ordering::Relaxed), 0);
    assert_eq!(state.retry_budget.active_requests(), 0);
}

#[tokio::test]
async fn active_stream_guard_tracks_global_gauge_and_unwinds_on_panic() {
    let _lock = STREAM_GUARD_TEST_LOCK.lock().await;
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let baseline = get_active_streams();

    {
        let _guard = ccr_rust::metrics::ActiveStreamGuard::with_counter(counter.clone());
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        assert_eq!(get_active_streams(), baseline + 1.0);
    }
    assert_eq!(counter.load(Ordering::Relaxed), 0);
    assert_eq!(get_active_streams(), baseline);

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = ccr_rust::metrics::ActiveStreamGuard::with_counter(counter.clone());
        assert_eq!(get_active_streams(), baseline + 1.0);
        panic!("simulated stream task panic");
    }));
    assert!(result.is_err());
    assert_eq!(counter.load(Ordering::Relaxed), 0);
    assert_eq!(get_active_streams(), baseline);
}

#[tokio::test]
async fn translated_short_sse_keeps_request_guard_after_upstream_eof_until_client_drains() {
    if skip_if_localhost_bind_unavailable(
        "translated_short_sse_keeps_request_guard_after_upstream_eof_until_client_drains",
    ) {
        return;
    }
    let _lock = STREAM_GUARD_TEST_LOCK.lock().await;
    let req_baseline = get_active_requests();
    let stream_baseline = get_active_streams();

    let upstream_eof_sent = Arc::new(AtomicBool::new(false));
    let eof_flag = upstream_eof_sent.clone();
    let app_mock = Router::new().route(
        "/messages",
        post(move || {
            let eof_flag = eof_flag.clone();
            async move {
                let payload = concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_short\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"test-model\",\"stop_reason\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"short\"}}\n\n",
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                );
                eof_flag.store(true, Ordering::SeqCst);
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::from(payload))
                    .unwrap()
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app_mock).await;
    });

    for (uri, payload) in [
        (
            "/v1/chat/completions",
            json!({
                "model": "mock,test-model",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true
            }),
        ),
        (
            "/v1/responses",
            json!({
                "model": "mock,test-model",
                "input": "hi",
                "stream": true
            }),
        ),
    ] {
        upstream_eof_sent.store(false, Ordering::SeqCst);
        let state = build_test_state(load_test_config(&format!("http://{addr}"), "anthropic"));
        let app = build_app(state.clone());
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(upstream_eof_sent.load(Ordering::SeqCst));

        // Hold the client-facing Response undrained while allowing background converter
        // tasks to read the entire internal body into the channel.
        sleep(Duration::from_millis(50)).await;
        assert_eq!(
            get_active_requests(),
            req_baseline + 1.0,
            "{uri} must keep request guard until client drains"
        );
        assert_eq!(state.retry_budget.active_requests(), 1);

        let _ = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        wait_for_guards_to_settle(&state, req_baseline, stream_baseline).await;
    }
}

#[tokio::test]
async fn forced_non_streaming_json_to_sse_fallback_counts_active_stream_until_drained() {
    if skip_if_localhost_bind_unavailable(
        "forced_non_streaming_json_to_sse_fallback_counts_active_stream_until_drained",
    ) {
        return;
    }
    let _lock = STREAM_GUARD_TEST_LOCK.lock().await;
    let req_baseline = get_active_requests();
    let stream_baseline = get_active_streams();

    let app_mock = Router::new().route(
        "/messages",
        post(|| async move {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "id": "msg_fallback",
                        "type": "message",
                        "role": "assistant",
                        "model": "test-model",
                        "content": [{"type": "text", "text": "fallback"}],
                        "stop_reason": "end_turn",
                        "usage": {"input_tokens": 3, "output_tokens": 1}
                    })
                    .to_string(),
                ))
                .unwrap()
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app_mock).await;
    });

    let config_json = json!({
        "Providers": [{
            "name": "mock",
            "api_base_url": format!("http://{addr}"),
            "api_key": "test-key",
            "models": ["test-model"],
            "protocol": "anthropic",
            "anthropic_version": "2023-06-01"
        }],
        "Router": { "default": "mock,test-model", "forceNonStreaming": true },
        "API_TIMEOUT_MS": 5000
    });
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_vec(&config_json).unwrap()).unwrap();
    let cfg = Config::from_file(config_path.to_str().unwrap()).unwrap();

    let state = build_test_state(cfg);
    let app = build_app(state.clone());
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "mock,test-model",
                        "messages": [{"role": "user", "content": "hi"}],
                        "stream": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    sleep(Duration::from_millis(30)).await;
    assert_eq!(get_active_requests(), req_baseline + 1.0);
    assert_eq!(get_active_streams(), stream_baseline + 1.0);
    assert_eq!(state.active_streams.load(Ordering::Relaxed), 1);

    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(body.contains("fallback"));
    wait_for_guards_to_settle(&state, req_baseline, stream_baseline).await;
}
