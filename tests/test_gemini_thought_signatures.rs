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
