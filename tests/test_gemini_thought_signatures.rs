// SPDX-License-Identifier: AGPL-3.0-or-later
//! Integration tests for authentic Gemini `thought_signature` capture and
//! round-trip replay across `/v1/responses` turns.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State as AxumState;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::{Json, Router};
use bytes::Bytes;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_stream::wrappers::ReceiverStream;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use ccr_rust::router::ThoughtSignatureCache;

const GEMINI_PATH: &str = "/generativelanguage.googleapis.com/v1beta/openai";
const GEMINI_CHAT_PATH: &str = "/generativelanguage.googleapis.com/v1beta/openai/chat/completions";
const BYPASS_SIG: &str = "skip_thought_signature_validator";

fn skip_if_localhost_bind_unavailable(test_name: &str) -> bool {
    if std::net::TcpListener::bind("127.0.0.1:0").is_ok() {
        return false;
    }
    eprintln!("Skipping {test_name}: cannot bind localhost sockets in this environment");
    true
}

fn build_app(config: ccr_rust::config::Config) -> Router {
    let state = ccr_rust::router::AppState {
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

fn load_config(providers: Value, default_route: &str) -> ccr_rust::config::Config {
    let config_json = json!({
        "Providers": providers,
        "Router": {
            "default": default_route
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
    ccr_rust::config::Config::from_file(config_path.to_str().unwrap()).unwrap()
}

fn extract_tool_call_signature(request_body: &Value, call_id: &str) -> Option<String> {
    let messages = request_body.get("messages")?.as_array()?;
    for message in messages {
        let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for tool_call in tool_calls {
            if tool_call.get("id").and_then(Value::as_str) == Some(call_id) {
                return tool_call
                    .pointer("/extra_content/google/thought_signature")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
        }
    }
    None
}

fn turn2_responses_request(model: &str, call_id: &str) -> Value {
    json!({
        "model": model,
        "instructions": "Continue after tool call",
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "Run pwd"}]
            },
            {
                "type": "function_call",
                "call_id": call_id,
                "name": "exec_command",
                "arguments": "{\"cmd\":\"pwd\"}"
            },
            {
                "type": "function_call_output",
                "call_id": call_id,
                "output": "/tmp"
            }
        ],
        "tools": [{
            "type": "function",
            "name": "exec_command",
            "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}
        }],
        "stream": false
    })
}

#[tokio::test]
async fn non_streaming_gemini_thought_signature_round_trip() {
    if skip_if_localhost_bind_unavailable("non_streaming_gemini_thought_signature_round_trip") {
        return;
    }
    let mock_server = MockServer::start().await;

    // Turn 1: Gemini returns an authentic thought_signature on tool_calls[0].
    Mock::given(method("POST"))
        .and(path(GEMINI_CHAT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-turn1",
            "object": "chat.completion",
            "created": 1730000001,
            "model": "gemini-4-hydrogen",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_nonstream_1",
                        "type": "function",
                        "function": {
                            "name": "exec_command",
                            "arguments": "{\"cmd\":\"pwd\"}"
                        },
                        "extra_content": {
                            "google": {
                                "thought_signature": "sig-authentic-1"
                            }
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })))
        .up_to_n_times(1)
        .expect(1)
        .mount(&mock_server)
        .await;

    // Turn 2: Gemini responds with final text after receiving the tool result.
    Mock::given(method("POST"))
        .and(path(GEMINI_CHAT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-turn2",
            "object": "chat.completion",
            "created": 1730000002,
            "model": "gemini-4-hydrogen",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "You are in /tmp."
                },
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 20, "completion_tokens": 6}
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let config = load_config(
        json!([{
            "name": "gemini",
            "api_base_url": format!("{}{}", mock_server.uri(), GEMINI_PATH),
            "api_key": "test-gemini-key",
            "models": ["gemini-4-hydrogen"]
        }]),
        "gemini,gemini-4-hydrogen",
    );
    let app = build_app(config);

    let turn1_req = json!({
        "model": "gemini,gemini-4-hydrogen",
        "instructions": "Use exec_command",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "Run pwd"}]
        }],
        "tools": [{
            "type": "function",
            "name": "exec_command",
            "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}
        }],
        "stream": false
    });

    let turn1_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&turn1_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(turn1_resp.status(), StatusCode::OK);

    let turn1_bytes = axum::body::to_bytes(turn1_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let turn1_json: Value = serde_json::from_slice(&turn1_bytes).unwrap();
    let fc = turn1_json["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call")
        .expect("Turn 1 should emit function_call");
    assert_eq!(fc["call_id"], "call_nonstream_1");

    let turn2_req = turn2_responses_request("gemini,gemini-4-hydrogen", "call_nonstream_1");
    let turn2_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&turn2_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(turn2_resp.status(), StatusCode::OK);

    let received = mock_server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    let turn2_upstream: Value = received[1].body_json().unwrap();
    let sig = extract_tool_call_signature(&turn2_upstream, "call_nonstream_1")
        .expect("Turn 2 upstream tool_call should carry thought_signature");
    assert_eq!(sig, "sig-authentic-1");
    assert_ne!(sig, BYPASS_SIG);
}

#[derive(Clone)]
struct StreamMockState {
    captured_requests: Arc<Mutex<Vec<Value>>>,
}

async fn start_streaming_gemini_mock() -> (String, Arc<Mutex<Vec<Value>>>) {
    let captured_requests = Arc::new(Mutex::new(Vec::new()));
    let state = StreamMockState {
        captured_requests: captured_requests.clone(),
    };

    let app = Router::new()
        .route(
            GEMINI_CHAT_PATH,
            post(
                |AxumState(state): AxumState<StreamMockState>, Json(body): Json<Value>| async move {
                    let turn = {
                        let mut guard = state.captured_requests.lock();
                        guard.push(body);
                        guard.len()
                    };

                    if turn == 1 {
                        let (tx, rx) =
                            tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
                        tokio::spawn(async move {
                            let chunks = [
                                format!(
                                    "data: {}\n\n",
                                    json!({
                                        "id": "chatcmpl-stream-1",
                                        "object": "chat.completion.chunk",
                                        "created": 1730000010,
                                        "model": "gemini-4-hydrogen",
                                        "choices": [{
                                            "index": 0,
                                            "delta": {
                                                "role": "assistant",
                                                "tool_calls": [{
                                                    "index": 0,
                                                    "id": "call_stream_2",
                                                    "type": "function",
                                                    "function": {"name": "exec_command", "arguments": "{\"cmd\":"}
                                                }]
                                            },
                                            "finish_reason": null
                                        }]
                                    })
                                ),
                                format!(
                                    "data: {}\n\n",
                                    json!({
                                        "id": "chatcmpl-stream-1",
                                        "object": "chat.completion.chunk",
                                        "created": 1730000010,
                                        "model": "gemini-4-hydrogen",
                                        "choices": [{
                                            "index": 0,
                                            "delta": {
                                                "tool_calls": [{
                                                    "index": 0,
                                                    "function": {"arguments": "\"pwd\"}"},
                                                    "extra_content": {
                                                        "google": {
                                                            "thought_signature": "sig-stream-2"
                                                        }
                                                    }
                                                }]
                                            },
                                            "finish_reason": null
                                        }]
                                    })
                                ),
                                format!(
                                    "data: {}\n\ndata: [DONE]\n\n",
                                    json!({
                                        "id": "chatcmpl-stream-1",
                                        "object": "chat.completion.chunk",
                                        "created": 1730000010,
                                        "model": "gemini-4-hydrogen",
                                        "choices": [{
                                            "index": 0,
                                            "delta": {},
                                            "finish_reason": "tool_calls"
                                        }],
                                        "usage": {"prompt_tokens": 11, "completion_tokens": 7}
                                    })
                                ),
                            ];
                            for chunk in chunks {
                                if tx.send(Ok(Bytes::from(chunk))).await.is_err() {
                                    break;
                                }
                                tokio::task::yield_now().await;
                            }
                        });

                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Body::from_stream(ReceiverStream::new(rx)))
                            .unwrap()
                    } else {
                        let resp_body = json!({
                            "id": "chatcmpl-stream-turn2",
                            "object": "chat.completion",
                            "created": 1730000011,
                            "model": "gemini-4-hydrogen",
                            "choices": [{
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "content": "Completed after streamed tool call."
                                },
                                "finish_reason": "stop"
                            }],
                            "usage": {"prompt_tokens": 22, "completion_tokens": 8}
                        });
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "application/json")
                            .body(Body::from(serde_json::to_vec(&resp_body).unwrap()))
                            .unwrap()
                    }
                },
            ),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), captured_requests)
}

#[tokio::test]
async fn streaming_gemini_thought_signature_round_trip() {
    if skip_if_localhost_bind_unavailable("streaming_gemini_thought_signature_round_trip") {
        return;
    }
    let (mock_base, captured_requests) = start_streaming_gemini_mock().await;

    let config = load_config(
        json!([{
            "name": "gemini",
            "api_base_url": format!("{}{}", mock_base, GEMINI_PATH),
            "api_key": "test-gemini-key",
            "models": ["gemini-4-hydrogen"]
        }]),
        "gemini,gemini-4-hydrogen",
    );
    let app = build_app(config);

    let turn1_req = json!({
        "model": "gemini,gemini-4-hydrogen",
        "instructions": "Stream tool call",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "Run pwd"}]
        }],
        "tools": [{
            "type": "function",
            "name": "exec_command",
            "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}
        }],
        "stream": true
    });

    let turn1_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&turn1_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(turn1_resp.status(), StatusCode::OK);

    // Fully drain the SSE stream so the tap observes every chunk.
    let sse_bytes = axum::body::to_bytes(turn1_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let sse_text = String::from_utf8_lossy(&sse_bytes);
    assert!(sse_text.contains("call_stream_2"));

    let turn2_req = turn2_responses_request("gemini,gemini-4-hydrogen", "call_stream_2");
    let turn2_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&turn2_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(turn2_resp.status(), StatusCode::OK);

    let recorded = captured_requests.lock().clone();
    assert_eq!(recorded.len(), 2);
    let sig = extract_tool_call_signature(&recorded[1], "call_stream_2")
        .expect("Turn 2 upstream tool_call should carry streamed thought_signature");
    assert_eq!(sig, "sig-stream-2");
    assert_ne!(sig, BYPASS_SIG);
}

#[tokio::test]
async fn cross_provider_fallback_uses_bypass_for_unknown_call_id() {
    if skip_if_localhost_bind_unavailable("cross_provider_fallback_uses_bypass_for_unknown_call_id")
    {
        return;
    }
    let mock_server = MockServer::start().await;

    // Turn 1 runs on a non-Gemini OpenAI provider ("other") that returns no signature.
    Mock::given(method("POST"))
        .and(path("/other/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-other-1",
            "object": "chat.completion",
            "created": 1730000020,
            "model": "other-model",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_cross_provider_1",
                        "type": "function",
                        "function": {
                            "name": "exec_command",
                            "arguments": "{\"cmd\":\"pwd\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    // Turn 2 hops to Gemini, which must inject the bypass sentinel because no
    // authentic signature was ever cached for `call_cross_provider_1`.
    Mock::given(method("POST"))
        .and(path(GEMINI_CHAT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-gemini-hop",
            "object": "chat.completion",
            "created": 1730000021,
            "model": "gemini-4-hydrogen",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Done after fallback."
                },
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 20, "completion_tokens": 6}
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let config = load_config(
        json!([
            {
                "name": "other",
                "api_base_url": format!("{}/other/v1", mock_server.uri()),
                "api_key": "test-other-key",
                "models": ["other-model"]
            },
            {
                "name": "gemini",
                "api_base_url": format!("{}{}", mock_server.uri(), GEMINI_PATH),
                "api_key": "test-gemini-key",
                "models": ["gemini-4-hydrogen"]
            }
        ]),
        "other,other-model",
    );
    let app = build_app(config);

    let turn1_req = json!({
        "model": "other,other-model",
        "instructions": "Use exec_command",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "Run pwd"}]
        }],
        "tools": [{
            "type": "function",
            "name": "exec_command",
            "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}
        }],
        "stream": false
    });
    let turn1_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&turn1_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(turn1_resp.status(), StatusCode::OK);

    let turn2_req = turn2_responses_request("gemini,gemini-4-hydrogen", "call_cross_provider_1");
    let turn2_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&turn2_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(turn2_resp.status(), StatusCode::OK);

    let received = mock_server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    let gemini_req: Value = received[1].body_json().unwrap();
    let sig = extract_tool_call_signature(&gemini_req, "call_cross_provider_1")
        .expect("cross-provider hop to Gemini should receive bypass thought_signature");
    assert_eq!(sig, BYPASS_SIG);
}

#[test]
fn thought_signature_cache_public_api_smoke() {
    let cache = ThoughtSignatureCache::with_limits(Duration::from_secs(60), 4);
    cache.record("call_pub", "sig-pub");
    cache.record("call_bypass", BYPASS_SIG);

    assert_eq!(cache.get("call_pub").as_deref(), Some("sig-pub"));
    assert_eq!(cache.get("call_bypass"), None);
}

#[tokio::test]
async fn parallel_indexless_gemini_sse_tool_calls_complete_cleanly_on_responses() {
    if skip_if_localhost_bind_unavailable(
        "parallel_indexless_gemini_sse_tool_calls_complete_cleanly_on_responses",
    ) {
        return;
    }
    let sse = concat!(
        "data: {\"id\":\"chatcmpl-gem-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gemini-4-hydrogen\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"extra_content\":{\"google\":{\"thought_signature\":\"sig-p1\"}},\"function\":{\"arguments\":\"{\\\"cmd\\\":\\\"pwd\\\"}\",\"name\":\"exec_command\"},\"id\":\"call_gem_1\",\"type\":\"function\"}]},\"index\":0}]}\n\n",
        "data: {\"id\":\"chatcmpl-gem-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gemini-4-hydrogen\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"function\":{\"arguments\":\"{\\\"cmd\\\":\\\"ls\\\"}\",\"name\":\"exec_command\"},\"id\":\"call_gem_2\",\"type\":\"function\"}]},\"index\":0}]}\n\n",
        "data: {\"id\":\"chatcmpl-gem-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gemini-4-hydrogen\",\"choices\":[{\"delta\":{\"role\":\"assistant\"},\"finish_reason\":\"stop\",\"index\":0}]}\n\n",
        "data: [DONE]\n\n",
    );
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(GEMINI_CHAT_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let config = load_config(
        json!([{
            "name": "gemini",
            "api_base_url": format!("{}{}", mock_server.uri(), GEMINI_PATH),
            "api_key": "test-gemini-key",
            "models": ["gemini-4-hydrogen"]
        }]),
        "gemini,gemini-4-hydrogen",
    );
    let app = build_app(config);
    let req_body = json!({
        "model": "gemini,gemini-4-hydrogen",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Run pwd and ls"}]}],
        "tools": [{"type": "function", "name": "exec_command", "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}}],
        "stream": true
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let payload = String::from_utf8(body.to_vec()).unwrap();
    let events: Vec<Value> = payload
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str(d).ok())
        .collect();
    let calls: Vec<_> = events
        .iter()
        .filter(|e| {
            e["type"] == "response.output_item.done" && e["item"]["type"] == "function_call"
        })
        .collect();
    assert_eq!(calls.len(), 2, "expected 2 function calls: {payload}");
    assert_eq!(calls[0]["item"]["call_id"], "call_gem_1");
    assert_eq!(calls[0]["item"]["arguments"], "{\"cmd\":\"pwd\"}");
    assert_eq!(calls[1]["item"]["call_id"], "call_gem_2");
    assert_eq!(calls[1]["item"]["arguments"], "{\"cmd\":\"ls\"}");
    assert!(events.iter().any(|e| e["type"] == "response.completed"));
    assert!(events.iter().all(|e| e["type"] != "response.failed"));
}

#[tokio::test]
async fn gemini_normalizer_appends_user_continuation_after_trailing_assistant_turn() {
    if skip_if_localhost_bind_unavailable(
        "gemini_normalizer_appends_user_continuation_after_trailing_assistant_turn",
    ) {
        return;
    }
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(GEMINI_CHAT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-cont",
            "object": "chat.completion",
            "created": 1,
            "model": "gemini-4-hydrogen",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Resumed cleanly."},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 12, "completion_tokens": 3}
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let config = load_config(
        json!([{
            "name": "gemini",
            "api_base_url": format!("{}{}", mock_server.uri(), GEMINI_PATH),
            "api_key": "test-gemini-key",
            "models": ["gemini-4-hydrogen"]
        }]),
        "gemini,gemini-4-hydrogen",
    );
    let app = build_app(config);
    let req_body = json!({
        "model": "gemini,gemini-4-hydrogen",
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Check status"}]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Checking now."}]}
        ],
        "stream": false
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let received = mock_server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let gemini_req: Value = received[0].body_json().unwrap();
    let messages = gemini_req["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["role"], "user");
    assert_eq!(messages.last().unwrap()["content"], "Continue.");
}

#[tokio::test]
async fn gemini_normalizer_pops_empty_assistant_turn_and_keeps_user_and_tool_call_turns() {
    if skip_if_localhost_bind_unavailable(
        "gemini_normalizer_pops_empty_assistant_turn_and_keeps_user_and_tool_call_turns",
    ) {
        return;
    }
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(GEMINI_CHAT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-norm",
            "object": "chat.completion",
            "created": 1,
            "model": "gemini-4-hydrogen",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "OK"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 2}
        })))
        .expect(2)
        .mount(&mock_server)
        .await;

    let config = load_config(
        json!([{
            "name": "gemini",
            "api_base_url": format!("{}{}", mock_server.uri(), GEMINI_PATH),
            "api_key": "test-gemini-key",
            "models": ["gemini-4-hydrogen"]
        }]),
        "gemini,gemini-4-hydrogen",
    );
    let app = build_app(config);

    // Case 1: trailing empty assistant turn is popped, leaving the user turn last without "Continue.".
    let empty_trailing_req = json!({
        "model": "gemini,gemini-4-hydrogen",
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Hello"}]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": ""}]}
        ],
        "stream": false
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&empty_trailing_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Case 2: trailing assistant turn carrying tool_calls is preserved without appending "Continue.".
    let tool_call_trailing_req = json!({
        "model": "gemini,gemini-4-hydrogen",
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Run it"}]},
            {"type": "function_call", "call_id": "call_1", "name": "ping", "arguments": "{}"}
        ],
        "stream": false
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&tool_call_trailing_req).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let received = mock_server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);

    let req1: Value = received[0].body_json().unwrap();
    let msgs1 = req1["messages"].as_array().unwrap();
    assert_eq!(msgs1.len(), 1);
    assert_eq!(msgs1[0]["role"], "user");
    assert_eq!(msgs1[0]["content"], "Hello");

    let req2: Value = received[1].body_json().unwrap();
    let msgs2 = req2["messages"].as_array().unwrap();
    assert_eq!(msgs2.last().unwrap()["role"], "assistant");
    assert!(msgs2.last().unwrap()["tool_calls"]
        .as_array()
        .is_some_and(|c| !c.is_empty()));
}

#[tokio::test]
async fn repeated_zero_index_parallel_tool_calls_stay_separate_across_responses_pipeline() {
    if skip_if_localhost_bind_unavailable(
        "repeated_zero_index_parallel_tool_calls_stay_separate_across_responses_pipeline",
    ) {
        return;
    }
    let sse = concat!(
        "data: {\"id\":\"chatcmpl-gem-z\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gemini-4-hydrogen\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"cmd\\\":\\\"pwd\\\"}\",\"name\":\"exec_command\"},\"id\":\"call_z1\",\"type\":\"function\"}]},\"index\":0}]}\n\n",
        "data: {\"id\":\"chatcmpl-gem-z\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gemini-4-hydrogen\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"cmd\\\":\\\"ls\\\"}\",\"name\":\"exec_command\"},\"id\":\"call_z2\",\"type\":\"function\"}]},\"index\":0}]}\n\n",
        "data: {\"id\":\"chatcmpl-gem-z\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gemini-4-hydrogen\",\"choices\":[{\"delta\":{\"role\":\"assistant\"},\"finish_reason\":\"tool_calls\",\"index\":0}]}\n\n",
        "data: [DONE]\n\n",
    );
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(GEMINI_CHAT_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let config = load_config(
        json!([{
            "name": "gemini",
            "api_base_url": format!("{}{}", mock_server.uri(), GEMINI_PATH),
            "api_key": "test-gemini-key",
            "models": ["gemini-4-hydrogen"]
        }]),
        "gemini,gemini-4-hydrogen",
    );
    let app = build_app(config);
    let req_body = json!({
        "model": "gemini,gemini-4-hydrogen",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Run pwd and ls"}]}],
        "tools": [{"type": "function", "name": "exec_command", "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}}],
        "stream": true
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let payload = String::from_utf8(body.to_vec()).unwrap();
    let events: Vec<Value> = payload
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str(d).ok())
        .collect();
    let calls: Vec<_> = events
        .iter()
        .filter(|e| {
            e["type"] == "response.output_item.done" && e["item"]["type"] == "function_call"
        })
        .collect();
    assert_eq!(calls.len(), 2, "expected 2 function calls: {payload}");
    assert_eq!(calls[0]["item"]["call_id"], "call_z1");
    assert_eq!(calls[1]["item"]["call_id"], "call_z2");
    assert!(events.iter().any(|e| e["type"] == "response.completed"));
    assert!(events.iter().all(|e| e["type"] != "response.failed"));
}

#[tokio::test]
async fn custom_tool_apply_patch_round_trip_streams_custom_tool_call_and_replays_history() {
    if skip_if_localhost_bind_unavailable(
        "custom_tool_apply_patch_round_trip_streams_custom_tool_call_and_replays_history",
    ) {
        return;
    }

    let patch_text = "*** Begin Patch\n*** Add File: demo.txt\n+hello\n*** End Patch";
    let wrapped_args = json!({ "input": patch_text }).to_string();
    let sse = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({
            "id": "chatcmpl-custom-1",
            "object": "chat.completion.chunk",
            "created": 1730000100,
            "model": "gemini-4-hydrogen",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_patch_1",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": wrapped_args
                        },
                        "extra_content": {
                            "google": {
                                "thought_signature": "sig-patch-1"
                            }
                        }
                    }]
                },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-custom-1",
            "object": "chat.completion.chunk",
            "created": 1730000100,
            "model": "gemini-4-hydrogen",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 12, "completion_tokens": 8}
        })
    );

    let mock_server = MockServer::start().await;

    // 1. Turn 1 streaming response calling custom tool `apply_patch`.
    Mock::given(method("POST"))
        .and(path(GEMINI_CHAT_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&mock_server)
        .await;

    // 2. Turn 2 history replay response after custom_tool_call + custom_tool_call_output.
    Mock::given(method("POST"))
        .and(path(GEMINI_CHAT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-custom-2",
            "object": "chat.completion",
            "created": 1730000101,
            "model": "gemini-4-hydrogen",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Applied demo.txt patch."},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 20, "completion_tokens": 5}
        })))
        .up_to_n_times(1)
        .expect(1)
        .mount(&mock_server)
        .await;

    // 3. Non-streaming `/v1/responses` call returning `custom_tool_call`.
    Mock::given(method("POST"))
        .and(path(GEMINI_CHAT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-custom-3",
            "object": "chat.completion",
            "created": 1730000102,
            "model": "gemini-4-hydrogen",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_patch_ns_1",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": wrapped_args
                        },
                        "extra_content": {
                            "google": {
                                "thought_signature": "sig-patch-ns"
                            }
                        }
                    }]
                },
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 12, "completion_tokens": 8}
        })))
        .up_to_n_times(1)
        .expect(1)
        .mount(&mock_server)
        .await;

    let config = load_config(
        json!([{
            "name": "gemini",
            "api_base_url": format!("{}{}", mock_server.uri(), GEMINI_PATH),
            "api_key": "test-gemini-key",
            "models": ["gemini-4-hydrogen"]
        }]),
        "gemini,gemini-4-hydrogen",
    );
    let app = build_app(config);

    let tools = json!([
        {
            "type": "function",
            "name": "exec_command",
            "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}
        },
        {
            "type": "custom",
            "name": "apply_patch",
            "description": "Apply a patch to files",
            "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"}
        }
    ]);

    // Turn 1: streaming `/v1/responses`
    let turn1_req = json!({
        "model": "gemini,gemini-4-hydrogen",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Add demo.txt"}]}],
        "tools": tools,
        "tool_choice": {"type": "custom", "name": "apply_patch"},
        "stream": true
    });
    let turn1_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&turn1_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(turn1_resp.status(), StatusCode::OK);
    let turn1_body = axum::body::to_bytes(turn1_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let turn1_payload = String::from_utf8(turn1_body.to_vec()).unwrap();
    let events: Vec<Value> = turn1_payload
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str(d).ok())
        .collect();

    assert!(
        events
            .iter()
            .all(|e| e["type"] != "response.function_call_arguments.delta"),
        "custom_tool_call must not emit response.function_call_arguments.delta: {turn1_payload}"
    );
    assert!(
        events.iter().any(|e| {
            e["type"] == "response.output_item.added"
                && e["item"]["type"] == "custom_tool_call"
                && e["item"]["call_id"] == "call_patch_1"
                && e["item"]["name"] == "apply_patch"
        }),
        "missing custom_tool_call output_item.added: {turn1_payload}"
    );
    let done_item = events
        .iter()
        .find(|e| {
            e["type"] == "response.output_item.done" && e["item"]["type"] == "custom_tool_call"
        })
        .expect("missing custom_tool_call output_item.done");
    assert_eq!(done_item["item"]["status"], "completed");
    assert_eq!(done_item["item"]["call_id"], "call_patch_1");
    assert_eq!(done_item["item"]["name"], "apply_patch");
    assert_eq!(done_item["item"]["input"], patch_text);

    let completed = events
        .iter()
        .find(|e| e["type"] == "response.completed")
        .expect("missing response.completed");
    let completed_output = completed["response"]["output"]
        .as_array()
        .expect("response.completed output array");
    assert!(completed_output.iter().any(|item| {
        item["type"] == "custom_tool_call"
            && item["status"] == "completed"
            && item["call_id"] == "call_patch_1"
            && item["name"] == "apply_patch"
            && item["input"] == patch_text
    }));

    // Turn 2: history replay with custom_tool_call + custom_tool_call_output
    let turn2_req = json!({
        "model": "gemini,gemini-4-hydrogen",
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Add demo.txt"}]},
            {
                "type": "custom_tool_call",
                "call_id": "call_patch_1",
                "name": "apply_patch",
                "input": patch_text
            },
            {
                "type": "custom_tool_call_output",
                "call_id": "call_patch_1",
                "output": "Success"
            }
        ],
        "tools": tools,
        "stream": false
    });
    let turn2_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&turn2_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(turn2_resp.status(), StatusCode::OK);

    // Non-streaming `/v1/responses` check
    let nonstream_req = json!({
        "model": "gemini,gemini-4-hydrogen",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Add demo.txt"}]}],
        "tools": tools,
        "stream": false
    });
    let nonstream_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&nonstream_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(nonstream_resp.status(), StatusCode::OK);
    let nonstream_bytes = axum::body::to_bytes(nonstream_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let nonstream_json: Value = serde_json::from_slice(&nonstream_bytes).unwrap();
    let nonstream_custom = nonstream_json["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "custom_tool_call")
        .expect("non-streaming /v1/responses should emit custom_tool_call");
    assert_eq!(nonstream_custom["status"], "completed");
    assert_eq!(nonstream_custom["call_id"], "call_patch_ns_1");
    assert_eq!(nonstream_custom["name"], "apply_patch");
    assert_eq!(nonstream_custom["input"], patch_text);

    // Verify captured upstream payloads
    let received = mock_server.received_requests().await.unwrap();
    assert_eq!(received.len(), 3);

    let turn1_upstream: Value = received[0].body_json().unwrap();
    let upstream_tools = turn1_upstream["tools"].as_array().unwrap();
    let apply_patch_tool = upstream_tools
        .iter()
        .find(|t| t["function"]["name"] == "apply_patch")
        .expect("apply_patch should be forwarded as a function tool");
    assert_eq!(apply_patch_tool["type"], "function");
    assert_eq!(
        apply_patch_tool["function"]["parameters"]["properties"]["input"]["type"],
        "string"
    );
    assert_eq!(
        turn1_upstream["tool_choice"],
        json!({"type": "function", "function": {"name": "apply_patch"}})
    );

    let turn2_upstream: Value = received[1].body_json().unwrap();
    let turn2_messages = turn2_upstream["messages"].as_array().unwrap();
    let assistant_tool_call = turn2_messages
        .iter()
        .filter_map(|m| m.get("tool_calls").and_then(Value::as_array))
        .flatten()
        .find(|tc| tc["id"] == "call_patch_1")
        .expect("Turn 2 upstream should replay apply_patch tool_call");
    assert_eq!(assistant_tool_call["function"]["name"], "apply_patch");
    let replayed_args: Value = serde_json::from_str(
        assistant_tool_call["function"]["arguments"]
            .as_str()
            .unwrap(),
    )
    .expect("replayed apply_patch arguments should be valid JSON");
    assert_eq!(replayed_args, json!({ "input": patch_text }));
    assert_eq!(
        assistant_tool_call["extra_content"]["google"]["thought_signature"],
        "sig-patch-1"
    );
}

#[tokio::test]
async fn messages_gemini_strips_thinking_and_maps_stop_with_tool_calls_to_tool_use() {
    if skip_if_localhost_bind_unavailable(
        "messages_gemini_strips_thinking_and_maps_stop_with_tool_calls_to_tool_use",
    ) {
        return;
    }

    let mock_server = MockServer::start().await;

    // 1. Non-streaming response: tool_calls + finish_reason "stop"
    Mock::given(method("POST"))
        .and(path(GEMINI_CHAT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-msg-ns",
            "object": "chat.completion",
            "created": 1730000200,
            "model": "gemini-4-hydrogen",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_msg_ns_1",
                        "type": "function",
                        "function": {
                            "name": "read_file",
                            "arguments": "{\"path\":\"demo.txt\"}"
                        }
                    }]
                },
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 14, "completion_tokens": 6}
        })))
        .up_to_n_times(1)
        .expect(1)
        .mount(&mock_server)
        .await;

    // 2. Streaming response: delta.tool_calls + finish_reason "stop"
    let sse = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({
            "id": "chatcmpl-msg-stream",
            "object": "chat.completion.chunk",
            "created": 1730000201,
            "model": "gemini-4-hydrogen",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_msg_stream_1",
                        "type": "function",
                        "function": {
                            "name": "read_file",
                            "arguments": "{\"path\":\"demo.txt\"}"
                        }
                    }]
                },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-msg-stream",
            "object": "chat.completion.chunk",
            "created": 1730000201,
            "model": "gemini-4-hydrogen",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 14, "completion_tokens": 6}
        })
    );
    Mock::given(method("POST"))
        .and(path(GEMINI_CHAT_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&mock_server)
        .await;

    let config = load_config(
        json!([{
            "name": "gemini",
            "api_base_url": format!("{}{}", mock_server.uri(), GEMINI_PATH),
            "api_key": "test-gemini-key",
            "models": ["gemini-4-hydrogen"]
        }]),
        "gemini,gemini-4-hydrogen",
    );
    let app = build_app(config);

    let base_req = |stream: bool| {
        json!({
            "model": "gemini,gemini-4-hydrogen",
            "max_tokens": 256,
            "thinking": {"type": "enabled", "budget_tokens": 1024},
            "messages": [{"role": "user", "content": "Read demo.txt"}],
            "tools": [{
                "name": "read_file",
                "description": "Read a file",
                "input_schema": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }
            }],
            "stream": stream
        })
    };

    // Non-streaming `/v1/messages`
    let ns_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&base_req(false)).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ns_resp.status(), StatusCode::OK);
    let ns_bytes = axum::body::to_bytes(ns_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let ns_json: Value = serde_json::from_slice(&ns_bytes).unwrap();
    assert_eq!(ns_json["stop_reason"], "tool_use");
    assert!(ns_json["content"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["type"] == "tool_use" && b["name"] == "read_file"));

    // Streaming `/v1/messages`
    let stream_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&base_req(true)).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stream_resp.status(), StatusCode::OK);
    let stream_bytes = axum::body::to_bytes(stream_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let stream_payload = String::from_utf8(stream_bytes.to_vec()).unwrap();
    let stream_events: Vec<Value> = stream_payload
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str(d).ok())
        .collect();
    assert!(
        stream_events.iter().any(|e| {
            e["type"] == "content_block_start"
                && e["content_block"]["type"] == "tool_use"
                && e["content_block"]["name"] == "read_file"
        }),
        "missing tool_use content_block_start: {stream_payload}"
    );
    let message_delta = stream_events
        .iter()
        .find(|e| e["type"] == "message_delta")
        .expect("missing message_delta");
    assert_eq!(message_delta["delta"]["stop_reason"], "tool_use");

    let received = mock_server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    for req in received {
        let upstream_body: Value = req.body_json().unwrap();
        assert!(
            upstream_body.get("thinking").is_none(),
            "Gemini OpenAI-compat upstream must not receive Anthropic 'thinking': {upstream_body}"
        );
    }
}
