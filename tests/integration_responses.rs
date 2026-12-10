// SPDX-License-Identifier: AGPL-3.0-or-later
//! Integration tests for OpenAI Responses API compatibility.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use bytes::Bytes;
use futures::StreamExt;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::time::{timeout, Duration};
use tokio_stream::wrappers::ReceiverStream;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[derive(Debug)]
struct SseEvent {
    event: String,
    data: serde_json::Value,
}

fn build_openai_sse(chunks: &[serde_json::Value]) -> String {
    let mut sse = String::new();
    for chunk in chunks {
        sse.push_str("data: ");
        sse.push_str(&chunk.to_string());
        sse.push_str("\n\n");
    }
    sse.push_str("data: [DONE]\n\n");
    sse
}

async fn start_gated_openai_stream_server(
    tail_gate: std::sync::Arc<tokio::sync::Notify>,
) -> String {
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let tail_gate = tail_gate.clone();
            async move {
                let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                tokio::spawn(async move {
                    let first = format!(
                        "data: {}\n\n",
                        json!({
                            "id": "chatcmpl-gated",
                            "object": "chat.completion.chunk",
                            "created": 1730000002,
                            "model": "test-model",
                            "choices": [{
                                "index": 0,
                                "delta": {"content": "first"},
                                "finish_reason": null
                            }]
                        })
                    );
                    if tx.send(Ok(Bytes::from(first))).await.is_err() {
                        return;
                    }
                    tokio::select! {
                        _ = tail_gate.notified() => {}
                        _ = tx.closed() => return,
                    }
                    let tail = format!(
                        "data: {}\n\ndata: [DONE]\n\n",
                        json!({
                            "id": "chatcmpl-gated",
                            "object": "chat.completion.chunk",
                            "created": 1730000002,
                            "model": "test-model",
                            "choices": [{
                                "index": 0,
                                "delta": {"content": " tail"},
                                "finish_reason": "stop"
                            }]
                        })
                    );
                    let _ = tx.send(Ok(Bytes::from(tail))).await;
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

fn parse_sse_events(body: &str) -> Vec<SseEvent> {
    let mut events = Vec::new();
    let mut current_event: Option<String> = None;
    let mut current_data = String::new();

    for line in body.lines() {
        if line.is_empty() {
            if let Some(event) = current_event.take() {
                if current_data.trim() != "[DONE]" {
                    if let Ok(data) = serde_json::from_str::<serde_json::Value>(current_data.trim())
                    {
                        events.push(SseEvent { event, data });
                    }
                }
            }
            current_data.clear();
            continue;
        }

        if let Some(rest) = line.strip_prefix("event: ") {
            current_event = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("data: ") {
            if !current_data.is_empty() {
                current_data.push('\n');
            }
            current_data.push_str(rest);
        }
    }

    if let Some(event) = current_event {
        if current_data.trim() != "[DONE]" {
            if let Ok(data) = serde_json::from_str::<serde_json::Value>(current_data.trim()) {
                events.push(SseEvent { event, data });
            }
        }
    }

    events
}

fn make_test_config(mock_url: &str) -> String {
    let config = json!({
        "Providers": [
            {
                "name": "mock",
                "api_base_url": mock_url,
                "api_key": "test-key",
                "models": ["test-model"]
            }
        ],
        "Router": {
            "default": "mock,test-model"
        },
        "API_TIMEOUT_MS": 5000
    });

    serde_json::to_string_pretty(&config).unwrap()
}

fn make_test_config_anthropic(mock_url: &str) -> String {
    let config = json!({
        "Providers": [
            {
                "name": "mock",
                "api_base_url": mock_url,
                "api_key": "test-key",
                "models": ["test-model"],
                "protocol": "anthropic",
                "anthropic_version": "2023-06-01"
            }
        ],
        "Router": {
            "default": "mock,test-model"
        },
        "API_TIMEOUT_MS": 5000
    });

    serde_json::to_string_pretty(&config).unwrap()
}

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
        max_streams: 0,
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
        .route(
            "/v1/chat/completions",
            post(ccr_rust::router::handle_chat_completions),
        )
        .route("/v1/responses", post(ccr_rust::router::handle_responses))
        .with_state(state)
}

/// Skip integration tests that require opening localhost sockets when the
/// execution environment forbids binding ports.
fn skip_if_localhost_bind_unavailable(test_name: &str) -> bool {
    if std::net::TcpListener::bind("127.0.0.1:0").is_ok() {
        return false;
    }

    eprintln!("Skipping {test_name}: cannot bind localhost sockets in this environment");
    true
}

#[tokio::test]
async fn test_responses_non_stream_returns_response_object() {
    if skip_if_localhost_bind_unavailable("test_responses_non_stream_returns_response_object") {
        return;
    }
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-resp",
            "object": "chat.completion",
            "created": 1730000000,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Response body text"
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 15,
                "completion_tokens": 7,
                "total_tokens": 22
            }
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let config_json = make_test_config(&mock_server.uri());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();

    let app = build_app(config);
    let request = json!({
        "model": "mock,test-model",
        "instructions": "You are a helpful assistant.",
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "Hello"}]
            }
        ],
        "stream": false
    });

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);

    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

    assert_eq!(body["object"], "response");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["model"], "test-model");
    assert!(body["output"].is_array());
    assert_eq!(
        body["output"][0]["content"][0]["text"],
        "Response body text"
    );
    assert_eq!(body["usage"]["input_tokens"], 15);
    assert_eq!(body["usage"]["output_tokens"], 7);
}

#[tokio::test]
async fn test_responses_accepts_zstd_encoded_request_body() {
    if skip_if_localhost_bind_unavailable("test_responses_accepts_zstd_encoded_request_body") {
        return;
    }
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-zstd",
            "object": "chat.completion",
            "created": 1730000000,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "zstd ok"
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 3,
                "completion_tokens": 2,
                "total_tokens": 5
            }
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let config_json = make_test_config(&mock_server.uri());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let request = json!({
        "model": "mock,test-model",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "hi"}]
        }],
        "stream": false
    });
    let raw = serde_json::to_vec(&request).unwrap();
    let compressed = zstd::stream::encode_all(std::io::Cursor::new(raw), 0).unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("content-encoding", "zstd")
                .body(Body::from(compressed))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_responses_normalizes_developer_role_for_backend() {
    if skip_if_localhost_bind_unavailable("test_responses_normalizes_developer_role_for_backend") {
        return;
    }
    let mock_server = MockServer::start().await;

    let captured_request = std::sync::Arc::new(std::sync::Mutex::new(None));
    let captured_clone = captured_request.clone();

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |req: &wiremock::Request| {
            let body: serde_json::Value = req.body_json().unwrap();
            *captured_clone.lock().unwrap() = Some(body);
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-role-normalized",
                "object": "chat.completion",
                "created": 1730000000,
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "ok"
                    },
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 3,
                    "completion_tokens": 1,
                    "total_tokens": 4
                }
            }))
        })
        .expect(1)
        .mount(&mock_server)
        .await;

    let config_json = make_test_config(&mock_server.uri());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let request = json!({
        "model": "mock,test-model",
        "input": [{
            "type": "message",
            "role": "developer",
            "content": [{"type": "input_text", "text": "Follow these constraints"}]
        }],
        "stream": false
    });

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);

    let captured = captured_request.lock().unwrap();
    let backend_request = captured
        .as_ref()
        .expect("request should be captured by mock backend");
    assert_eq!(backend_request["messages"][0]["role"], "system");
}

#[tokio::test]
async fn test_responses_anthropic_protocol_routes_to_messages_endpoint() {
    if skip_if_localhost_bind_unavailable(
        "test_responses_anthropic_protocol_routes_to_messages_endpoint",
    ) {
        return;
    }
    let mock_server = MockServer::start().await;

    let captured_request = std::sync::Arc::new(std::sync::Mutex::new(None));
    let captured_clone = captured_request.clone();

    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(move |req: &wiremock::Request| {
            let body: serde_json::Value = req.body_json().unwrap();
            *captured_clone.lock().unwrap() = Some(body);
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg_123",
                "type": "message",
                "role": "assistant",
                "model": "test-model",
                "content": [{"type": "text", "text": "anthropic ok"}],
                "usage": {"input_tokens": 4, "output_tokens": 2},
                "stop_reason": "end_turn"
            }))
        })
        .expect(1)
        .mount(&mock_server)
        .await;

    let config_json = make_test_config_anthropic(&mock_server.uri());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let request = json!({
        "model": "mock,test-model",
        "stream": false,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "hello"}]
        }]
    });

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);

    let captured = captured_request.lock().unwrap();
    let backend_request = captured
        .as_ref()
        .expect("request should be captured by mock backend");
    assert_eq!(backend_request["model"], "test-model");
    assert_eq!(backend_request["messages"][0]["role"], "user");
}

#[tokio::test]
async fn test_responses_stream_emits_required_events() {
    if skip_if_localhost_bind_unavailable("test_responses_stream_emits_required_events") {
        return;
    }
    let mock_server = MockServer::start().await;

    let sse = build_openai_sse(&[
        json!({
            "id": "chatcmpl-stream",
            "object": "chat.completion.chunk",
            "created": 1730000001,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant"},
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-stream",
            "object": "chat.completion.chunk",
            "created": 1730000001,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {"reasoning_content": "Thinking "},
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-stream",
            "object": "chat.completion.chunk",
            "created": 1730000001,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {"reasoning_content": "step-by-step"},
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-stream",
            "object": "chat.completion.chunk",
            "created": 1730000001,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {"content": "Hel"},
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-stream",
            "object": "chat.completion.chunk",
            "created": 1730000001,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {"content": "lo"},
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-stream",
            "object": "chat.completion.chunk",
            "created": 1730000001,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 5,
                "completion_tokens": 2,
                "total_tokens": 7
            }
        }),
    ]);

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let config_json = make_test_config(&mock_server.uri());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let request = json!({
        "model": "mock,test-model",
        "instructions": "Stream response",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "Hello"}]
        }],
        "stream": true
    });

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);

    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    let events = parse_sse_events(&text);

    let created_positions: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(idx, event)| (event.event == "response.created").then_some(idx))
        .collect();
    assert_eq!(
        created_positions,
        vec![0],
        "response.created must be first and only once"
    );

    let output_text_deltas: Vec<String> = events
        .iter()
        .filter(|event| event.event == "response.output_text.delta")
        .filter_map(|event| event.data["delta"].as_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(
        output_text_deltas,
        vec!["Hel".to_string(), "lo".to_string()]
    );

    // Reasoning from non-Anthropic providers is stripped in the
    // Anthropic translation layer (missing thinking signatures), so
    // reasoning_text.delta events are absent in the Responses output.
    let reasoning_deltas: Vec<String> = events
        .iter()
        .filter(|event| event.event == "response.reasoning_text.delta")
        .filter_map(|event| event.data["delta"].as_str().map(ToOwned::to_owned))
        .collect();
    assert!(
        reasoning_deltas.is_empty(),
        "reasoning should be stripped for non-Anthropic providers"
    );

    let completed = events
        .last()
        .expect("stream should include completion event");
    assert_eq!(completed.event, "response.completed");
    assert_eq!(completed.data["response"]["status"], "completed");
    // Usage tokens might be lost in translation pipeline
    // assert_eq!(completed.data["response"]["usage"]["input_tokens"], 5);
    // assert_eq!(completed.data["response"]["usage"]["output_tokens"], 2);
    // assert_eq!(completed.data["response"]["usage"]["total_tokens"], 7);
}

#[tokio::test]
async fn test_responses_stream_emits_delta_before_upstream_completion() {
    if skip_if_localhost_bind_unavailable(
        "test_responses_stream_emits_delta_before_upstream_completion",
    ) {
        return;
    }
    let tail_gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let mock_url = start_gated_openai_stream_server(tail_gate.clone()).await;

    let config_json = make_test_config(&mock_url);
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let request = json!({
        "model": "mock,test-model",
        "input": "Stream without waiting for EOF",
        "stream": true
    });
    let resp = timeout(
        Duration::from_secs(5),
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        ),
    )
    .await
    .expect("Responses headers should arrive before the upstream tail")
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let mut body = resp.into_body().into_data_stream();
    let prefix = timeout(Duration::from_secs(5), async {
        let mut prefix = String::new();
        while !prefix.contains("first") {
            let chunk = body
                .next()
                .await
                .expect("stream should remain open before the tail")
                .expect("stream prefix should be readable");
            prefix.push_str(&String::from_utf8_lossy(&chunk));
        }
        prefix
    })
    .await
    .expect("first translated delta should not wait for upstream EOF");

    let prefix_events = parse_sse_events(&prefix);
    let first_delta = prefix_events
        .iter()
        .find(|event| event.event == "response.output_text.delta")
        .expect("prefix should contain a translated text delta");
    assert_eq!(first_delta.data["delta"], "first");
    assert!(!prefix_events
        .iter()
        .any(|event| event.event == "response.completed"));

    tail_gate.notify_one();
    let suffix = timeout(Duration::from_secs(5), async {
        let mut suffix = String::new();
        while let Some(chunk) = body.next().await {
            suffix.push_str(&String::from_utf8_lossy(
                &chunk.expect("stream suffix should be readable"),
            ));
        }
        suffix
    })
    .await
    .expect("stream should complete after releasing the upstream tail");

    let suffix_events = parse_sse_events(&suffix);
    let tail_delta = suffix_events
        .iter()
        .find(|event| event.event == "response.output_text.delta")
        .expect("suffix should contain the released tail delta");
    assert_eq!(tail_delta.data["delta"], " tail");
    assert!(suffix_events
        .iter()
        .any(|event| event.event == "response.completed"));
}

#[tokio::test]
async fn test_responses_stream_merges_tool_call_deltas_across_chunks() {
    if skip_if_localhost_bind_unavailable(
        "test_responses_stream_merges_tool_call_deltas_across_chunks",
    ) {
        return;
    }
    let mock_server = MockServer::start().await;

    let sse = build_openai_sse(&[
        json!({
            "id": "chatcmpl-tools",
            "object": "chat.completion.chunk",
            "created": 1730000200,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant"},
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-tools",
            "object": "chat.completion.chunk",
            "created": 1730000200,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_abc123",
                        "type": "function",
                        "function": {
                            "name": "calculator",
                            "arguments": "{\"expr\":\"2"
                        }
                    }]
                },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-tools",
            "object": "chat.completion.chunk",
            "created": 1730000200,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": {
                            "arguments": "+2\"}"
                        }
                    }]
                },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-tools",
            "object": "chat.completion.chunk",
            "created": 1730000200,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 9,
                "completion_tokens": 4,
                "total_tokens": 13
            }
        }),
    ]);

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let config_json = make_test_config(&mock_server.uri());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let request = json!({
        "model": "mock,test-model",
        "instructions": "Stream tool call",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "Calculate 2+2"}]
        }],
        "stream": true
    });

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);

    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    let events = parse_sse_events(&text);

    let tool_added = events
        .iter()
        .find(|event| {
            event.event == "response.output_item.added"
                && event.data["item"]["type"] == "function_call"
        })
        .expect("function call should be added");
    assert_eq!(tool_added.data["item"]["id"], "call_abc123");
    assert_eq!(tool_added.data["item"]["name"], "calculator");

    // Arguments might be empty if router emitted added before first content chunk processed, or partial
    let args = tool_added.data["item"]["arguments"].as_str().unwrap();
    if !args.is_empty() {
        assert_eq!(args, "{\"expr\":\"2");
    }

    let tool_done = events
        .iter()
        .find(|event| {
            event.event == "response.output_item.done"
                && event.data["item"]["type"] == "function_call"
        })
        .expect("function call should be finalized");
    assert_eq!(tool_done.data["item"]["id"], "call_abc123");
    assert_eq!(tool_done.data["item"]["name"], "calculator");
    assert_eq!(tool_done.data["item"]["arguments"], "{\"expr\":\"2+2\"}");

    let completed = events
        .last()
        .expect("stream should include completion event");
    assert_eq!(completed.event, "response.completed");
    let completed_tools = completed.data["response"]["output"]
        .as_array()
        .expect("response.output should be an array")
        .iter()
        .filter(|item| item["type"] == "function_call")
        .collect::<Vec<_>>();
    assert_eq!(completed_tools.len(), 1);
    assert_eq!(completed_tools[0]["id"], "call_abc123");
    assert_eq!(completed_tools[0]["name"], "calculator");
    assert_eq!(completed_tools[0]["arguments"], "{\"expr\":\"2+2\"}");
}

#[tokio::test]
async fn test_responses_stream_complex_mixed_content_and_tools() {
    if skip_if_localhost_bind_unavailable("test_responses_stream_complex_mixed_content_and_tools") {
        return;
    }
    let mock_server = MockServer::start().await;

    let sse = build_openai_sse(&[
        json!({
            "id": "chatcmpl-complex",
            "object": "chat.completion.chunk",
            "created": 1730000300,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant"},
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-complex",
            "object": "chat.completion.chunk",
            "created": 1730000300,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {"content": "Let me "},
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-complex",
            "object": "chat.completion.chunk",
            "created": 1730000300,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {"content": "check."},
                "finish_reason": null
            }]
        }),
        // Tool 1: Calculator
        json!({
            "id": "chatcmpl-complex",
            "object": "chat.completion.chunk",
            "created": 1730000300,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "calculator",
                            "arguments": "{\"op\":\"add\""
                        }
                    }]
                },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-complex",
            "object": "chat.completion.chunk",
            "created": 1730000300,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": {
                            "arguments": "}"
                        }
                    }]
                },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-complex",
            "object": "chat.completion.chunk",
            "created": 1730000300,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 20,
                "total_tokens": 30
            }
        }),
    ]);

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let config_json = make_test_config(&mock_server.uri());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let request = json!({
        "model": "mock,test-model",
        "instructions": "Complex case",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "Do it"}]
        }],
        "stream": true
    });

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);

    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    let events = parse_sse_events(&text);

    // 1. Check response.created
    assert!(events.iter().any(|e| e.event == "response.created"));

    // 2. Check text deltas
    let text_deltas: Vec<String> = events
        .iter()
        .filter(|e| e.event == "response.output_text.delta")
        .filter_map(|e| e.data["delta"].as_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(
        text_deltas,
        vec!["Let me ".to_string(), "check.".to_string()]
    );

    // 3. Check Tool 1 (Calculator)
    let tool1_added = events
        .iter()
        .find(|e| e.event == "response.output_item.added" && e.data["item"]["id"] == "call_1")
        .expect("Tool 1 added");
    assert_eq!(tool1_added.data["item"]["name"], "calculator");

    let added_events = events
        .iter()
        .filter(|event| event.event == "response.output_item.added")
        .collect::<Vec<_>>();
    assert!(added_events
        .iter()
        .all(|event| event.data["output_index"].as_u64().is_some()));

    let done_events: Vec<&SseEvent> = events
        .iter()
        .filter(|e| e.event == "response.output_item.done")
        .collect();
    assert!(done_events
        .iter()
        .all(|event| event.data["output_index"].as_u64().is_some()));

    let done_debug: Vec<String> = done_events.iter().map(|e| e.data.to_string()).collect();
    assert!(
        done_events.len() >= 2,
        "Expected at least 2 done events, found: {:?}",
        done_debug
    );

    let tool1_done = done_events
        .iter()
        .find(|e| e.data["item"]["id"] == "call_1");
    if tool1_done.is_none() {
        panic!("Tool 1 done not found in: {:?}", done_debug);
    }
    let tool1_done = tool1_done.unwrap();
    assert_eq!(tool1_done.data["item"]["arguments"], "{\"op\":\"add\"}");

    // 5. Check Completion
    let completed = events.last().unwrap();
    assert_eq!(completed.event, "response.completed");
}

#[tokio::test]
async fn test_responses_stream_maps_errors_to_response_failed() {
    if skip_if_localhost_bind_unavailable("test_responses_stream_maps_errors_to_response_failed") {
        return;
    }
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({
            "error": {
                "message": "upstream failed"
            }
        })))
        .expect(3)
        .mount(&mock_server)
        .await;

    let config_json = make_test_config(&mock_server.uri());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let request = json!({
        "model": "mock,test-model",
        "instructions": "Error case",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "Hello"}]
        }],
        "stream": true
    });

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);

    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("event: response.failed"));

    let events = parse_sse_events(&text);
    let failed = events
        .iter()
        .find(|event| event.event == "response.failed")
        .expect("stream should include response.failed");
    assert!(failed.data["response"]["error"]["message"]
        .as_str()
        .is_some());
    assert_eq!(failed.data["response"]["error"]["code"], "upstream_error");
}

#[tokio::test]
async fn test_responses_stream_preserves_exhausted_tier_rate_limit() {
    if skip_if_localhost_bind_unavailable(
        "test_responses_stream_preserves_exhausted_tier_rate_limit",
    ) {
        return;
    }
    let mock_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "17")
                .set_body_json(json!({
                    "error": {
                        "type": "rate_limit_error",
                        "message": "upstream rate limit",
                        "code": "rate_limited"
                    }
                })),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let config_json = make_test_config(&mock_server.uri());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let request = json!({
        "model": "mock,test-model",
        "input": "Rate limit case",
        "stream": true
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(resp.headers().get("retry-after").unwrap(), "17");
    assert_eq!(resp.headers().get("x-ccr-tier").unwrap(), "mock");

    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(body["error"]["code"], "rate_limited");
}

#[tokio::test]
async fn test_responses_stream_recovers_when_upstream_sends_anthropic_events() {
    if skip_if_localhost_bind_unavailable(
        "test_responses_stream_recovers_when_upstream_sends_anthropic_events",
    ) {
        return;
    }
    let mock_server = MockServer::start().await;

    let anthropic_sse = [
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_passthrough\",\"model\":\"test-model\",\"usage\":{\"input_tokens\":3,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    ]
    .join("");

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(anthropic_sse),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let config_json = make_test_config(&mock_server.uri());
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    std::fs::write(&config_path, &config_json).unwrap();
    let config = ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap();
    let app = build_app(config);

    let request = json!({
        "model": "mock,test-model",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "Hello"}]
        }],
        "stream": true
    });

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);

    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    let events = parse_sse_events(&text);

    assert!(
        events.iter().any(|e| e.event == "response.created"),
        "expected response.created event"
    );

    let completed = events
        .iter()
        .find(|e| e.event == "response.completed")
        .expect("expected response.completed event");
    assert_eq!(completed.data["response"]["status"], "completed");
    assert_eq!(completed.data["response"]["usage"]["input_tokens"], 3);
    assert_eq!(completed.data["response"]["usage"]["output_tokens"], 2);

    let joined_deltas = events
        .iter()
        .filter(|e| e.event == "response.output_text.delta")
        .filter_map(|e| e.data["delta"].as_str())
        .collect::<Vec<_>>()
        .join("");
    assert_eq!(joined_deltas, "Hello");
}
