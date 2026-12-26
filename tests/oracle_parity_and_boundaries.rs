// SPDX-License-Identifier: AGPL-3.0-or-later
//! Executable behavioral oracle for `docs/behavioral-oracle.md` Domains 4-9.
//!
//! `ORACLE-*` labels below are work-order IDs, not verbatim doc headings:
//! `oracle_stream_01` is the work-order stream/non-stream parity contract
//! (its pre-stream non-200 half is doc `ORACLE-STREAM-02`), `oracle_stream_02`
//! is doc `ORACLE-STREAM-01`, and `oracle_stream_03` is the work-order
//! SSE-parser contract (doc `ORACLE-STREAM-03` is malformed reasoning
//! metadata). The `oracle_trans_*` names follow the work order while the docs
//! split that behavior across `ORACLE-TRANS-02`/`ORACLE-TRANS-03`;
//! `oracle_xform_01_*`, `oracle_xform_02`, `oracle_cfg_*`,
//! `oracle_metrics_*`, and `oracle_cli_01..03` match the doc IDs. Domain 9's
//! graceful-shutdown half (`ORACLE-CLI-04`) lives in `tests/test_shutdown.rs`.
//!
//! Every test pairs a positive assertion with a negative control that a
//! nearby wrong implementation would fail.
//!
//! `docs/behavioral-oracle.md` remains stale for empty `maxtoken` options:
//! it says they are rejected, but `src/transformer/builtin.rs` defaults to
//! `65536` when `max_tokens` is omitted. Reconciling the canonical document
//! is product/docs work outside this test-only change.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use ccr_rust::config::{Config, PersistenceConfig, PersistenceMode, TransformerEntry};
use ccr_rust::frontend::FrontendType;
use ccr_rust::mcp::catalog::ToolCatalog;
use ccr_rust::mcp::protocol::McpTool;
use ccr_rust::metrics::{
    increment_active_requests, increment_active_streams, init_persistence, metrics_handler,
};
use ccr_rust::ratelimit::RateLimitTracker;
use ccr_rust::router::{stream_anthropic_response_with_tracking, AppState, BoxByteStream};
use ccr_rust::routing::EwmaTracker;
use ccr_rust::sse::{SseFrameDecoder, StreamVerifyCtx};
use ccr_rust::transformer::{Transformer, TransformerChain, TransformerRegistry};
use futures::StreamExt;
use serde_json::{json, Value};
use std::env;
use std::process::Command;
use tower::ServiceExt;

mod support;
use support::worker_report;

/// Serializes app-level tests so global Prometheus gauges are not disturbed
/// while the `/metrics` scrape test measures an exact delta.
fn metrics_lock() -> parking_lot::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<parking_lot::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| parking_lot::Mutex::new(())).lock()
}

// ---------------------------------------------------------------------------
// Shared fixtures
// ---------------------------------------------------------------------------

fn base_config(upstream: &str) -> Value {
    json!({
        "Providers": [{
            "name": "mock",
            "api_base_url": upstream,
            "api_key": "test-key",
            "models": ["m"]
        }],
        "Router": {"default": "mock,m"},
        "API_TIMEOUT_MS": 5000
    })
}

fn app_for_config(config: &Value) -> Router {
    let config = support::load_config(config);
    let state = AppState::from_config(config).unwrap();
    Router::new()
        .route("/v1/messages", post(ccr_rust::router::handle_messages))
        .route(
            "/v1/chat/completions",
            post(ccr_rust::router::handle_chat_completions),
        )
        .with_state(state)
}

fn openai_request(stream: bool) -> Value {
    json!({
        "model": "mock,m",
        "messages": [{"role": "user", "content": "Weather in Paris?"}],
        "stream": stream
    })
}

fn anthropic_request(stream: bool) -> Value {
    json!({
        "model": "mock,m",
        "max_tokens": 256,
        "messages": [{"role": "user", "content": "Weather in Paris?"}],
        "stream": stream
    })
}

fn success_completion() -> Value {
    json!({
        "id": "chatcmpl-oracle",
        "object": "chat.completion",
        "created": 1,
        "model": "m",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": "Hello from mock",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "get_weather",
                        "arguments": "{\"city\":\"Paris\"}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 11, "completion_tokens": 7}
    })
}

fn success_stream_body() -> String {
    let mut body = String::new();
    for chunk in [
        json!({
            "id": "chatcmpl-oracle",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": "Hello from mock"},
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-oracle",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "get_weather",
                        "arguments": "{\"city\":\"Paris\"}"
                    }
                }]},
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-oracle",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "m",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
        }),
        json!({
            "id": "chatcmpl-oracle",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "m",
            "choices": [],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7}
        }),
    ] {
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

/// A chat-completions upstream that records every request body. `fail_status`
/// makes every request answer with that HTTP status and a JSON error body.
async fn spawn_chat_upstream(
    fail_status: Option<u16>,
) -> (String, Arc<parking_lot::Mutex<Vec<Value>>>) {
    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let state = requests.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move |body: Bytes| {
            let state = state.clone();
            async move {
                let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                state.lock().push(value.clone());
                if let Some(status) = fail_status {
                    return (
                        StatusCode::from_u16(status).expect("valid status"),
                        Json(json!({"error": {"message": "mock upstream unavailable"}})),
                    )
                        .into_response();
                }
                if value["stream"] == Value::Bool(true) {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(success_stream_body()))
                        .unwrap()
                } else {
                    Json(success_completion()).into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), requests)
}

async fn send_request(
    app: &Router,
    uri: &'static str,
    body: &Value,
    headers: &[(&'static str, &'static str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(
            builder
                .body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, headers, bytes.to_vec())
}

fn sse_payloads(body: &str) -> Vec<&str> {
    body.split("\n\n")
        .flat_map(|frame| frame.lines())
        .filter_map(|line| line.strip_prefix("data: "))
        .collect()
}

type ToolSummary = (String, String, Value);
type UsageSummary = (u64, u64);
type ResponseSummary = (String, Vec<ToolSummary>, UsageSummary);

fn assert_expected_answer(summary: &ResponseSummary, path: &str) {
    let (content, tools, usage) = summary;
    assert_eq!(content, "Hello from mock", "content lost on {path}");
    assert_eq!(tools.len(), 1, "tool call count changed on {path}");
    assert_eq!(tools[0].0, "call_1", "tool call id lost on {path}");
    assert_eq!(tools[0].1, "get_weather", "tool name lost on {path}");
    assert_eq!(
        tools[0].2,
        json!({"city": "Paris"}),
        "tool arguments lost on {path}"
    );
    assert_eq!(*usage, (11, 7), "usage tokens lost on {path}");
}

fn openai_json_summary(body: &Value) -> ResponseSummary {
    let message = body["choices"][0]["message"]
        .as_object()
        .expect("OpenAI response is missing choices[0].message");
    let content = message["content"]
        .as_str()
        .expect("OpenAI response content is not a string");
    let calls = message["tool_calls"]
        .as_array()
        .expect("OpenAI response tool_calls is not an array");
    let tools = calls
        .iter()
        .map(|call| {
            let id = call["id"]
                .as_str()
                .expect("OpenAI tool call id is not a string");
            let name = call["function"]["name"]
                .as_str()
                .expect("OpenAI tool call function.name is not a string");
            let arguments = call["function"]["arguments"]
                .as_str()
                .expect("OpenAI tool call arguments are not a string");
            let arguments = serde_json::from_str(arguments)
                .expect("OpenAI tool call arguments are not valid JSON");
            (id.to_string(), name.to_string(), arguments)
        })
        .collect();
    let prompt_tokens = body["usage"]["prompt_tokens"]
        .as_u64()
        .expect("OpenAI usage.prompt_tokens is not a u64");
    let completion_tokens = body["usage"]["completion_tokens"]
        .as_u64()
        .expect("OpenAI usage.completion_tokens is not a u64");
    (
        content.to_string(),
        tools,
        (prompt_tokens, completion_tokens),
    )
}

fn openai_stream_summary(body: &str) -> ResponseSummary {
    let mut content = String::new();
    let mut tools: Vec<(String, String, String)> = Vec::new();
    let mut usage = (0, 0);
    for payload in sse_payloads(body) {
        if payload == "[DONE]" {
            continue;
        }
        let value = serde_json::from_str::<Value>(payload)
            .expect("OpenAI stream contained a malformed JSON payload");
        let choices = value["choices"]
            .as_array()
            .expect("OpenAI stream chunk is missing a choices array");
        if let Some(choice) = choices.first() {
            if let Some(text) = choice["delta"].get("content").filter(|v| !v.is_null()) {
                content.push_str(
                    text.as_str()
                        .expect("OpenAI stream delta.content is not a string"),
                );
            }
            if let Some(calls) = choice["delta"]["tool_calls"].as_array() {
                for call in calls {
                    let index = call["index"]
                        .as_u64()
                        .expect("OpenAI stream tool call index is not a u64")
                        as usize;
                    while tools.len() <= index {
                        tools.push((String::new(), String::new(), String::new()));
                    }
                    if let Some(id) = call.get("id").filter(|id| !id.is_null()) {
                        tools[index].0 = id
                            .as_str()
                            .expect("OpenAI stream tool call id is not a string")
                            .to_string();
                    }
                    if let Some(name) = call["function"].get("name").filter(|name| !name.is_null())
                    {
                        tools[index].1 = name
                            .as_str()
                            .expect("OpenAI stream tool call name is not a string")
                            .to_string();
                    }
                    if let Some(arguments) = call["function"]
                        .get("arguments")
                        .filter(|arguments| !arguments.is_null())
                    {
                        tools[index].2.push_str(
                            arguments
                                .as_str()
                                .expect("OpenAI stream tool call arguments are not a string"),
                        );
                    }
                }
            }
        }
        if let Some(reported) = value.get("usage").filter(|usage| !usage.is_null()) {
            let reported = reported
                .as_object()
                .expect("OpenAI stream usage is not an object");
            usage = (
                reported["prompt_tokens"]
                    .as_u64()
                    .expect("OpenAI stream usage.prompt_tokens is not a u64"),
                reported["completion_tokens"]
                    .as_u64()
                    .expect("OpenAI stream usage.completion_tokens is not a u64"),
            );
        }
    }
    let tools = tools
        .into_iter()
        .map(|(id, name, arguments)| {
            (
                id,
                name,
                serde_json::from_str(&arguments)
                    .expect("OpenAI stream tool call arguments are not valid JSON"),
            )
        })
        .collect();
    (content, tools, usage)
}

// ---------------------------------------------------------------------------
// Domain 4: streaming vs non-streaming parity
// ---------------------------------------------------------------------------

/// ORACLE-STREAM-01: `stream: true` and `stream: false` produce the same
/// content, tool calls, and usage on both client protocols, and a pre-stream
/// upstream error keeps the same terminal status on both paths.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn oracle_stream_01_stream_and_non_stream_are_equivalent_across_protocols() {
    let _guard = metrics_lock();
    let (upstream, _requests) = spawn_chat_upstream(None).await;
    let app = app_for_config(&base_config(&upstream));

    let (status, _, body) =
        send_request(&app, "/v1/chat/completions", &openai_request(false), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let openai_json = openai_json_summary(&serde_json::from_slice(&body).unwrap());
    assert_expected_answer(&openai_json, "OpenAI non-stream");

    let (status, _, body) =
        send_request(&app, "/v1/chat/completions", &openai_request(true), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let openai_stream = openai_stream_summary(&String::from_utf8(body).unwrap());
    assert_eq!(openai_stream, openai_json, "OpenAI stream != non-stream");
    assert_expected_answer(&openai_stream, "OpenAI stream");

    let (status, _, body) = send_request(
        &app,
        "/v1/messages",
        &anthropic_request(false),
        &[("anthropic-version", "2023-06-01")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let anthropic_json = anthropic_json_summary(&serde_json::from_slice(&body).unwrap());
    assert_expected_answer(&anthropic_json, "Anthropic non-stream");

    let (status, _, body) = send_request(
        &app,
        "/v1/messages",
        &anthropic_request(true),
        &[("anthropic-version", "2023-06-01")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let anthropic_stream = anthropic_stream_summary(&String::from_utf8(body).unwrap());
    assert_eq!(
        anthropic_stream, anthropic_json,
        "Anthropic stream != non-stream"
    );
    assert_expected_answer(&anthropic_stream, "Anthropic stream");

    // Cross-protocol equivalence: the same upstream answer reaches both
    // client surfaces with the same content, tool identity, and usage.
    assert_eq!(openai_json, anthropic_json);

    // Negative control: an upstream pre-stream failure is never masked by a
    // 200 SSE envelope, and both stream and non-stream paths terminate with
    // the same status.
    let (failing, _failing_requests) = spawn_chat_upstream(Some(503)).await;
    for (uri, body, headers) in [
        ("/v1/chat/completions", openai_request(false), vec![]),
        ("/v1/chat/completions", openai_request(true), vec![]),
        (
            "/v1/messages",
            anthropic_request(false),
            vec![("anthropic-version", "2023-06-01")],
        ),
        (
            "/v1/messages",
            anthropic_request(true),
            vec![("anthropic-version", "2023-06-01")],
        ),
    ] {
        // A fresh app keeps circuit-breaker state from an earlier request
        // from changing the terminal attempt count for this one.
        let failing_app = app_for_config(&base_config(&failing));
        let (status, response_headers, response_body) =
            send_request(&failing_app, uri, &body, &headers).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "masked error for {uri}"
        );
        let content_type = response_headers
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .expect("content-type missing from terminal error response");
        assert!(
            !content_type.starts_with("text/event-stream"),
            "pre-stream error was wrapped in a 200 SSE envelope: {content_type}"
        );
        let error =
            serde_json::from_slice::<Value>(&response_body).expect("terminal error body is JSON");
        // The fresh app's circuit breaker opens after three upstream
        // failures, so the fourth configured retry is skipped.
        assert_eq!(
            error,
            json!({
                "error": {
                    "type": "server_error",
                    "message": "All 1 backend tier(s) failed after 3 attempt(s) across 1 sweep(s)",
                    "code": "service_unavailable"
                }
            }),
            "terminal error body changed for {uri}"
        );
        let request_id = response_headers
            .get("x-ccr-request-id")
            .and_then(|value| value.to_str().ok())
            .expect("x-ccr-request-id missing from terminal error");
        assert!(
            !request_id.is_empty(),
            "x-ccr-request-id was empty for {uri}"
        );
        assert_eq!(
            response_headers
                .get("x-ccr-served-route")
                .and_then(|value| value.to_str().ok()),
            Some("mock,m"),
            "x-ccr-served-route was not preserved for {uri}"
        );
    }
}

fn stream_context(tracker: &Arc<RateLimitTracker>, generation: u64) -> StreamVerifyCtx {
    StreamVerifyCtx {
        tier_name: "oracle-stream-tier".to_string(),
        frontend: FrontendType::ClaudeCode,
        served_model: "m".to_string(),
        ratelimit_key: "oracle-stream-route".to_string(),
        ratelimit_generation: generation,
        local_estimate: 1,
        ratelimit_tracker: Some(tracker.clone()),
        admission_permit: None,
        rate_limit_info: None,
        stream_start: std::time::Instant::now(),
        stream_idle_timeout: Duration::from_secs(1),
        pricing: None,
        circuit_attempt: None,
    }
}

fn byte_stream(payload: &'static str) -> BoxByteStream {
    Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
        Bytes::from(payload),
    )]))
}

async fn drain(response: Response) {
    let mut body = response.into_body().into_data_stream();
    while body.next().await.is_some() {}
}

async fn run_anthropic_stream(
    tracker: &Arc<RateLimitTracker>,
    generation: u64,
    payload: &'static str,
) {
    let response = stream_anthropic_response_with_tracking(
        byte_stream(payload),
        8,
        stream_context(tracker, generation),
        TransformerChain::new(),
    )
    .await;
    drain(response).await;
}

/// ORACLE-STREAM-02: a clean terminal stream clears route backoff, while a
/// truncated or transport-error stream leaves it active. A stale generation
/// cannot clear a newer backoff even on a clean stream.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn oracle_stream_02_clean_terminal_clears_backoff_but_errors_preserve_it() {
    const CLEAN: &str =
        "data: {\"type\":\"message_start\"}\n\ndata: {\"type\":\"message_stop\"}\n\n";
    const TRUNCATED: &str = "data: {\"type\":\"message_start\"}\n\n";

    // stream_anthropic_response_with_tracking increments the global
    // ccr_active_streams gauge; hold the metrics lock so the exact-delta
    // scrape test cannot observe a transient stream.
    let _guard = metrics_lock();
    let tracker = Arc::new(RateLimitTracker::new());
    let route = "oracle-stream-route";
    tracker.record_429(route, Some(Duration::from_secs(30)));
    let generation = tracker.generation(route);
    assert!(tracker.has_backoff(route));
    run_anthropic_stream(&tracker, generation, CLEAN).await;
    assert!(
        !tracker.has_backoff(route),
        "clean terminal stream did not clear backoff"
    );

    let tracker = Arc::new(RateLimitTracker::new());
    tracker.record_429(route, Some(Duration::from_secs(30)));
    let generation = tracker.generation(route);
    run_anthropic_stream(&tracker, generation, TRUNCATED).await;
    assert!(
        tracker.has_backoff(route),
        "truncated stream cleared route backoff"
    );

    let tracker = Arc::new(RateLimitTracker::new());
    tracker.record_429(route, Some(Duration::from_secs(30)));
    let generation = tracker.generation(route);
    let connect_error = reqwest::get("http://127.0.0.1:1/")
        .await
        .expect_err("closed port must fail");
    let error_stream = Box::pin(futures::stream::iter([
        Ok::<Bytes, reqwest::Error>(Bytes::from(TRUNCATED)),
        Err(connect_error),
    ]));
    let response = stream_anthropic_response_with_tracking(
        error_stream,
        8,
        stream_context(&tracker, generation),
        TransformerChain::new(),
    )
    .await;
    drain(response).await;
    assert!(
        tracker.has_backoff(route),
        "transport-error stream cleared route backoff"
    );

    // Negative control for the generation guard: a request that started
    // before the 429 must not erase the newer backoff.
    let tracker = Arc::new(RateLimitTracker::new());
    tracker.record_429(route, Some(Duration::from_secs(30)));
    run_anthropic_stream(&tracker, 0, CLEAN).await;
    assert!(
        tracker.has_backoff(route),
        "stale generation cleared a newer 429 backoff"
    );
}

/// ORACLE-STREAM-03: SSE parser framing edge cases are deterministic and
/// bounded. A BOM corrupts only the field it prefixes, comments are ignored
/// in place, and malformed `data:` framing is dropped rather than fabricated.
#[test]
fn oracle_stream_03_parser_handles_bom_comments_and_malformed_framing() {
    // BOM before `event:` loses the event name but keeps the payload.
    let mut decoder = SseFrameDecoder::new();
    let frames = decoder
        .push("\u{feff}event: message_start\ndata: {\"type\":\"message_start\"}\n\n".as_bytes());
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].event, None);
    assert_eq!(frames[0].data, "{\"type\":\"message_start\"}");

    // Control: the same frame without a BOM keeps its event name.
    let mut decoder = SseFrameDecoder::new();
    let frames = decoder.push(b"event: message_start\ndata: {\"type\":\"message_start\"}\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].event.as_deref(), Some("message_start"));

    // Keep-alive comments are ignored, alone and inside a frame.
    let mut decoder = SseFrameDecoder::new();
    assert!(decoder.push(b": keep-alive\n\n").is_empty());
    let frames = decoder.push(b": keep-alive\ndata: {\"type\":\"message_stop\"}\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "{\"type\":\"message_stop\"}");
    let frames = decoder.push(b"data: one\n: mid-comment\ndata: two\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "one\ntwo");

    // A `data` field missing its colon is not valid framing and is dropped.
    let mut decoder = SseFrameDecoder::new();
    assert!(decoder.push(b"data not-json\n\n").is_empty());

    // A `data:` field split across chunks is reassembled.
    let mut decoder = SseFrameDecoder::new();
    assert!(decoder.push(b"da").is_empty());
    let frames = decoder.push(b"ta: {\"ok\":true}\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "{\"ok\":true}");

    // Negative control: an unterminated mid-line tail is not a frame; it is
    // dropped whole instead of emitting a partial payload.
    let mut decoder = SseFrameDecoder::new();
    assert!(decoder.push(b"data: {\"truncated").is_empty());
    assert!(decoder.finish().is_empty());
    assert_eq!(decoder.dropped_frame_count(), 1);
}

// ---------------------------------------------------------------------------
// Domain 5: request translation
// ---------------------------------------------------------------------------

/// ORACLE-TRANS-01: a `tool_result` user turn becomes exactly one `tool`
/// message and never a phantom duplicate `user` message.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn oracle_trans_01_anthropic_tool_result_has_no_phantom_user_message() {
    let _guard = metrics_lock();
    let (upstream, requests) = spawn_chat_upstream(None).await;
    let app = app_for_config(&base_config(&upstream));

    let request = json!({
        "model": "mock,m",
        "max_tokens": 256,
        "messages": [
            {"role": "user", "content": "What is the weather?"},
            {"role": "assistant", "content": [
                {"type": "text", "text": "Let me check."},
                {"type": "tool_use", "id": "toolu_01", "name": "get_weather",
                 "input": {"city": "Paris"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_01", "content": "sunny"}
            ]}
        ]
    });
    let (status, _, _body) = send_request(
        &app,
        "/v1/messages",
        &request,
        &[("anthropic-version", "2023-06-01")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let recorded = requests.lock().clone();
    assert_eq!(recorded.len(), 1);
    let messages = recorded[0]["messages"]
        .as_array()
        .expect("upstream messages array");
    let roles: Vec<&str> = messages
        .iter()
        .map(|message| message["role"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        roles,
        vec!["user", "assistant", "tool"],
        "phantom user message in {:?}",
        recorded[0]["messages"]
    );
    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(messages[2]["tool_call_id"], "toolu_01");
    assert_eq!(messages[2]["content"], "sunny");
    assert!(
        !recorded[0].to_string().contains("tool_result"),
        "tool_result block leaked into a second user message: {}",
        recorded[0]["messages"]
    );

    // Positive control: a mixed user turn keeps its non-tool_result blocks.
    let mixed = json!({
        "model": "mock,m",
        "max_tokens": 256,
        "messages": [
            {"role": "user", "content": "What is the weather?"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_02", "name": "get_weather", "input": {}}
            ]},
            {"role": "user", "content": [
                {"type": "text", "text": "Thanks."},
                {"type": "tool_result", "tool_use_id": "toolu_02", "content": "sunny"}
            ]}
        ]
    });
    let (status, _, _) = send_request(
        &app,
        "/v1/messages",
        &mixed,
        &[("anthropic-version", "2023-06-01")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let recorded = requests.lock().clone();
    let messages = recorded[1]["messages"]
        .as_array()
        .expect("upstream messages array");
    let roles: Vec<&str> = messages
        .iter()
        .map(|message| message["role"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(roles, vec!["user", "assistant", "tool", "user"]);
    assert_eq!(messages[3]["content"], "Thanks.");
}

/// ORACLE-TRANS-02: missing `tool_use` identity defaults to
/// `toolu_unknown`/`tool`, and `system` arrays keep only non-empty text
/// blocks without emitting an empty system message.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn oracle_trans_02_tool_use_defaults_and_system_blocks_are_bounded() {
    let _guard = metrics_lock();
    let (upstream, requests) = spawn_chat_upstream(None).await;
    let app = app_for_config(&base_config(&upstream));

    let missing_identity = json!({
        "model": "mock,m",
        "max_tokens": 64,
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "input": {"city": "Paris"}}
            ]}
        ]
    });
    let (status, _, _) = send_request(
        &app,
        "/v1/messages",
        &missing_identity,
        &[("anthropic-version", "2023-06-01")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tool_call = requests.lock()[0]["messages"][1]["tool_calls"][0].clone();
    assert_eq!(tool_call["id"], "toolu_unknown");
    assert_eq!(tool_call["function"]["name"], "tool");
    assert_eq!(
        serde_json::from_str::<Value>(tool_call["function"]["arguments"].as_str().unwrap())
            .unwrap(),
        json!({"city": "Paris"})
    );

    // Negative control: explicit identity is preserved verbatim.
    let explicit = json!({
        "model": "mock,m",
        "max_tokens": 64,
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_keep", "name": "get_weather",
                 "input": {"city": "Paris"}}
            ]}
        ]
    });
    let (status, _, _) = send_request(
        &app,
        "/v1/messages",
        &explicit,
        &[("anthropic-version", "2023-06-01")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tool_call = requests.lock()[1]["messages"][1]["tool_calls"][0].clone();
    assert_eq!(tool_call["id"], "toolu_keep");
    assert_eq!(tool_call["function"]["name"], "get_weather");

    // A system array with non-text and empty blocks yields exactly one
    // system message with the non-empty text.
    let system_request = json!({
        "model": "mock,m",
        "max_tokens": 64,
        "system": [
            {"type": "text", "text": "You are terse."},
            {"type": "image", "source": {"type": "url", "url": "https://example.test/x.png"}}
        ],
        "messages": [{"role": "user", "content": "hi"}]
    });
    let (status, _, _) = send_request(
        &app,
        "/v1/messages",
        &system_request,
        &[("anthropic-version", "2023-06-01")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let messages = requests.lock()[2]["messages"].clone();
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[0]["content"], "You are terse.");

    // Negative control: an all-non-text system array emits no system message.
    let empty_system = json!({
        "model": "mock,m",
        "max_tokens": 64,
        "system": [
            {"type": "image", "source": {"type": "url", "url": "https://example.test/x.png"}},
            {"type": "text", "text": ""}
        ],
        "messages": [{"role": "user", "content": "hi"}]
    });
    let (status, _, _) = send_request(
        &app,
        "/v1/messages",
        &empty_system,
        &[("anthropic-version", "2023-06-01")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let messages = requests.lock()[3]["messages"].clone();
    assert_eq!(messages.as_array().unwrap().len(), 1);
    assert_eq!(messages[0]["role"], "user");
}

// ---------------------------------------------------------------------------
// Domain 6: transformer registry and execution order
// ---------------------------------------------------------------------------

struct RecordingTransformer {
    label: &'static str,
    log: Arc<parking_lot::Mutex<Vec<String>>>,
}

impl Transformer for RecordingTransformer {
    fn transform_request(&self, mut request: Value) -> anyhow::Result<Value> {
        self.log.lock().push(format!("{}:request", self.label));
        request["stages"] = json!([self.label]);
        Ok(request)
    }

    fn transform_response(&self, mut response: Value) -> anyhow::Result<Value> {
        self.log.lock().push(format!("{}:response", self.label));
        response["stages"] = json!([self.label]);
        Ok(response)
    }

    fn name(&self) -> &str {
        self.label
    }
}

/// ORACLE-XFORM-01: request transforms run in chain order and response
/// transforms run in exact reverse order.
#[test]
fn oracle_xform_01_request_and_response_transformers_run_in_reverse_order() {
    let log = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let mut registry = TransformerRegistry::new();
    registry.register(
        "oracle-a",
        Arc::new(RecordingTransformer {
            label: "oracle-a",
            log: log.clone(),
        }),
    );
    registry.register(
        "oracle-b",
        Arc::new(RecordingTransformer {
            label: "oracle-b",
            log: log.clone(),
        }),
    );
    let chain = registry.build_chain(&[
        TransformerEntry::Name("oracle-a".to_string()),
        TransformerEntry::Name("oracle-b".to_string()),
    ]);
    chain.apply_request(json!({})).unwrap();
    chain.apply_response(json!({})).unwrap();
    assert_eq!(
        *log.lock(),
        vec![
            "oracle-a:request",
            "oracle-b:request",
            "oracle-b:response",
            "oracle-a:response"
        ]
    );

    // Negative control: reversal is relative to the built chain, not a fixed
    // global order; reversing the entries reverses both stages.
    let log = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let mut registry = TransformerRegistry::new();
    registry.register(
        "oracle-a",
        Arc::new(RecordingTransformer {
            label: "oracle-a",
            log: log.clone(),
        }),
    );
    registry.register(
        "oracle-b",
        Arc::new(RecordingTransformer {
            label: "oracle-b",
            log: log.clone(),
        }),
    );
    let chain = registry.build_chain(&[
        TransformerEntry::Name("oracle-b".to_string()),
        TransformerEntry::Name("oracle-a".to_string()),
    ]);
    chain.apply_request(json!({})).unwrap();
    chain.apply_response(json!({})).unwrap();
    assert_eq!(
        *log.lock(),
        vec![
            "oracle-b:request",
            "oracle-a:request",
            "oracle-a:response",
            "oracle-b:response"
        ]
    );
}

/// ORACLE-XFORM-01 (config half): provider-level and model-override
/// transformers are concatenated provider-first for requests, and the
/// response stage reverses that exact concatenation.
#[cfg(unix)]
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn oracle_xform_01_provider_and_model_override_chain_is_concatenated() {
    use std::os::unix::fs::PermissionsExt;

    let _guard = metrics_lock();
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let order_file = root.join("order.log");
    let script = root.join("record-stage.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '%s:%s\\n' \"$CCR_PLUGIN_NAME\" \"$CCR_STAGE\" >> \"$ORDER_FILE\"\nexec cat\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let empty_plugins_dir = root.join("plugins");
    std::fs::create_dir(&empty_plugins_dir).unwrap();
    std::fs::write(&order_file, b"").unwrap();

    let (upstream, _requests) = spawn_chat_upstream(None).await;
    let mut config = base_config(&upstream);
    config["Providers"][0]["transformer"] = json!({
        "use": ["oracle-plugin-a"],
        "m": {"use": ["oracle-plugin-b"]}
    });
    config["Plugins"] = json!({
        "dir": empty_plugins_dir.to_str().unwrap(),
        "plugins": {
            "oracle-plugin-a": {
                "command": script.to_str().unwrap(),
                "env": {"ORDER_FILE": order_file.to_str().unwrap()}
            },
            "oracle-plugin-b": {
                "command": script.to_str().unwrap(),
                "env": {"ORDER_FILE": order_file.to_str().unwrap()}
            }
        }
    });
    let app = app_for_config(&config);
    let (status, _, _) =
        send_request(&app, "/v1/chat/completions", &openai_request(false), &[]).await;
    assert_eq!(status, StatusCode::OK);

    let order = std::fs::read_to_string(&order_file).unwrap();
    let stages: Vec<&str> = order.lines().collect();
    assert_eq!(
        stages,
        vec![
            "oracle-plugin-a:request",
            "oracle-plugin-b:request",
            "oracle-plugin-b:response",
            "oracle-plugin-a:response"
        ],
        "provider+model-override transformer order was not reversed on response"
    );
}

/// ORACLE-XFORM-02: `maxtoken` exists only through `create_with_options`,
/// is reserved, and rejects malformed or conflicting options.
#[test]
fn oracle_xform_02_option_only_builtins_and_invalid_option_handling() {
    let registry = TransformerRegistry::new();
    assert!(
        !registry.names().iter().any(|name| name == "maxtoken"),
        "option-only built-in must not be a registry-map key"
    );
    assert!(
        registry
            .reserved_names()
            .iter()
            .any(|name| name == "maxtoken"),
        "option-only built-in must stay reserved"
    );

    let valid = registry
        .create_with_options("maxtoken", &json!({"max_tokens": 8192}))
        .expect("valid maxtoken options must construct a transformer");
    assert_eq!(valid.name(), "maxtoken");
    let defaulted = registry
        .create_with_options("maxtoken", &json!({}))
        .expect("omitted maxtoken options default to the documented limit");
    assert_eq!(defaulted.name(), "maxtoken");

    for invalid in [
        json!({"max_tokens": 0}),
        json!({"max_tokens": "8192"}),
        json!({"only_if_missing": true, "override_if_higher": true}),
    ] {
        let error = registry
            .create_with_options_checked("maxtoken", &invalid)
            .err()
            .expect("invalid maxtoken options were accepted");
        assert!(error.contains("maxtoken"), "{error}");
        assert!(
            registry.create_with_options("maxtoken", &invalid).is_none(),
            "unchecked factory accepted invalid options: {invalid}"
        );
    }

    let chain = registry.build_chain(&[TransformerEntry::Name("maxtoken".to_string())]);
    assert_eq!(chain.len(), 1);
    let capped = chain.apply_request(json!({"max_tokens": 100_000})).unwrap();
    assert_eq!(capped["max_tokens"], 65_536);
}

// ---------------------------------------------------------------------------
// Domain 7: fail-closed config validation
// ---------------------------------------------------------------------------

fn load_config_result(config: &Value) -> anyhow::Result<Config> {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.json");
    std::fs::write(&path, serde_json::to_vec(config).unwrap()).unwrap();
    Config::from_file(path.to_str().unwrap())
}

/// ORACLE-CFG-01: unknown keys fail closed with dotted paths, while
/// documentation keys remain exempt.
#[test]
fn oracle_cfg_01_unknown_keys_fail_closed_but_documentation_keys_pass() {
    let valid = json!({
        "Providers": [{
            "name": "p1",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "real",
            "models": ["m"]
        }],
        "Router": {
            "default": "p1,m",
            "_comment": "documentation keys are explicitly exempt"
        }
    });
    load_config_result(&valid).expect("valid config with documentation key must load");

    let mut typo = valid.clone();
    typo["Router"]["typoKey"] = json!(true);
    let error = load_config_result(&typo)
        .expect_err("unknown Router key must fail closed")
        .to_string();
    assert!(
        error.contains("unknown configuration key `Router.typoKey`"),
        "{error}"
    );

    let mut top_level = valid.clone();
    top_level["unknownTopLevel"] = json!(1);
    let error = load_config_result(&top_level)
        .expect_err("unknown top-level key must fail closed")
        .to_string();
    assert!(
        error.contains("unknown configuration key `ConfigFile.unknownTopLevel`"),
        "{error}"
    );
}

/// ORACLE-CFG-02: dynamic-order numeric and route bounds reject invalid
/// values with the exact dotted field path.
#[test]
fn oracle_cfg_02_numeric_and_route_bounds_reject_invalid_values() {
    let valid = json!({
        "Providers": [{
            "name": "p1",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "real",
            "models": ["m"]
        }],
        "Router": {
            "default": "p1,m",
            "dynamicOrder": {"weights": {"maxBurnRatePctPerHour": 50.0}}
        }
    });
    load_config_result(&valid).expect("finite positive dynamic-order weights must load");

    let mut zero = valid.clone();
    zero["Router"]["dynamicOrder"]["weights"]["maxBurnRatePctPerHour"] = json!(0.0);
    let error = load_config_result(&zero)
        .expect_err("zero maxBurnRatePctPerHour must fail validation")
        .to_string();
    assert!(
        error.contains("Router.dynamicOrder.weights.maxBurnRatePctPerHour"),
        "{error}"
    );

    let mut bad_route = valid.clone();
    bad_route["Router"]["dynamicOrder"] = json!({"tiers": [{"route": "no-comma"}]});
    let error = load_config_result(&bad_route)
        .expect_err("malformed dynamic-order route must fail validation")
        .to_string();
    assert!(
        error.contains("Router.dynamicOrder.tiers[0].route"),
        "{error}"
    );
}

/// ORACLE-CFG-03: unexpanded credential placeholders and unpaired auth
/// listeners fail closed.
#[test]
fn oracle_cfg_03_unexpanded_credentials_and_unpaired_listeners_fail_closed() {
    let base = json!({
        "Providers": [{
            "name": "p1",
            "api_base_url": "http://127.0.0.1:9",
            "api_key": "real",
            "models": ["m"]
        }],
        "Router": {"default": "p1,m"}
    });

    let mut paired = base.clone();
    paired["CLIENT_API_KEY"] = json!("client-key");
    paired["AUTH_PORT"] = json!(4455);
    load_config_result(&paired).expect("paired CLIENT_API_KEY + AUTH_PORT must load");

    let mut unpaired = base.clone();
    unpaired["CLIENT_API_KEY"] = json!("client-key");
    let error = load_config_result(&unpaired)
        .expect_err("CLIENT_API_KEY without AUTH_PORT must fail closed")
        .to_string();
    assert!(
        error.contains("CLIENT_API_KEY and AUTH_PORT must be configured together"),
        "{error}"
    );

    let mut unexpanded = base;
    unexpanded["Providers"][0]["api_key"] = json!("${CCR_ORACLE_MISSING_ENV_VAR}");
    let error = load_config_result(&unexpanded)
        .expect_err("unexpanded credential placeholder must fail closed")
        .to_string();
    assert!(
        error.contains("unexpanded credential references")
            && error.contains("provider 'p1' api_key"),
        "{error}"
    );
}

// ---------------------------------------------------------------------------
// Domain 8: metrics and persistence
// ---------------------------------------------------------------------------

async fn scrape_metrics() -> String {
    let response = metrics_handler().await.into_response();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn gauge_value(text: &str, name: &str) -> Option<f64> {
    text.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let metric = parts.next()?;
        if metric != name {
            return None;
        }
        parts.next()?.parse::<f64>().ok()
    })
}

/// ORACLE-METRICS-01: a Prometheus scrape exposes the active request and
/// stream gauges and reflects live increments.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn oracle_metrics_01_scrape_exposes_active_request_and_stream_gauges() {
    let _guard = metrics_lock();
    let baseline = scrape_metrics().await;
    let baseline_requests = gauge_value(&baseline, "ccr_active_requests")
        .expect("ccr_active_requests missing from baseline scrape");
    let baseline_streams = gauge_value(&baseline, "ccr_active_streams")
        .expect("ccr_active_streams missing from baseline scrape");

    increment_active_requests(1);
    increment_active_streams(1);
    let active = scrape_metrics().await;
    assert_eq!(
        gauge_value(&active, "ccr_active_requests"),
        Some(baseline_requests + 1.0)
    );
    assert_eq!(
        gauge_value(&active, "ccr_active_streams"),
        Some(baseline_streams + 1.0)
    );
    increment_active_requests(-1);
    increment_active_streams(-1);
    let settled = scrape_metrics().await;
    assert_eq!(
        gauge_value(&settled, "ccr_active_requests"),
        Some(baseline_requests),
        "ccr_active_requests did not return to baseline"
    );
    assert_eq!(
        gauge_value(&settled, "ccr_active_streams"),
        Some(baseline_streams),
        "ccr_active_streams did not return to baseline"
    );
}

/// ORACLE-METRICS-02: Redis persistence fails loudly when unconfigured, and
/// an unreachable Redis target errors instead of silently no-oping.
#[tokio::test]
async fn oracle_metrics_02_redis_persistence_fails_loudly_when_unconfigured() {
    const CHILD_ENV: &str = "CCR_ORACLE_REDIS_MISSING_URL_CHILD";
    if env::var(CHILD_ENV).as_deref() == Ok("1") {
        let ewma_tracker = EwmaTracker::new();
        let unconfigured = PersistenceConfig {
            mode: PersistenceMode::Redis,
            redis_url: None,
            ..PersistenceConfig::default()
        };
        let error = init_persistence(&unconfigured, &ewma_tracker)
            .expect_err("unconfigured Redis persistence must fail loudly")
            .to_string();
        assert!(
            error.contains("Persistence.mode=redis requires Persistence.redis_url"),
            "{error}"
        );
        return;
    }

    let ewma_tracker = EwmaTracker::new();
    let disabled = PersistenceConfig::default();
    init_persistence(&disabled, &ewma_tracker)
        .expect("Persistence.mode=none is a valid no-op target");

    // `init_persistence` reads `CCR_REDIS_URL` when `redis_url` is `None`,
    // so exercise the truly missing-URL case in a child test process with
    // that inherited setting removed rather than mutating shared process state.
    let output = Command::new(env::current_exe().expect("locate current test executable"))
        .arg("--exact")
        .arg("oracle_metrics_02_redis_persistence_fails_loudly_when_unconfigured")
        .arg("--nocapture")
        .env_remove("CCR_REDIS_URL")
        .env(CHILD_ENV, "1")
        .output()
        .expect("spawn isolated Redis URL child test process");
    assert!(
        output.status.success(),
        "isolated missing-Redis-URL child failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let unreachable = PersistenceConfig {
        mode: PersistenceMode::Redis,
        redis_url: Some("redis://127.0.0.1:1/0".to_string()),
        ..PersistenceConfig::default()
    };
    let error = init_persistence(&unreachable, &ewma_tracker)
        .expect_err("unreachable Redis target must fail loudly")
        .to_string();
    assert!(error.contains("Failed to connect to Redis"), "{error}");
}

// ---------------------------------------------------------------------------
// Domain 9: CLI worker inspection and status boundaries
// ---------------------------------------------------------------------------

fn isolated_command(root: &std::path::Path) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ccr-rust"));
    command.env_clear().env("HOME", root);
    for variable in ["SystemRoot", "WINDIR", "PATH", "RUST_BACKTRACE"] {
        if let Some(value) = std::env::var_os(variable) {
            command.env(variable, value);
        }
    }
    command
}

fn workers_output(root: &std::path::Path, arguments: &[&str]) -> std::process::Output {
    isolated_command(root)
        .args([
            "workers",
            "--runs-dir",
            root.to_str().expect("runs directory is valid Unicode"),
            "--json",
        ])
        .args(arguments)
        .output()
        .expect("run ccr-rust workers")
}

fn workers_json(root: &std::path::Path, arguments: &[&str]) -> Value {
    let output = workers_output(root, arguments);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "workers command failed: {arguments:?}\nstdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("stdout was not JSON for {arguments:?}: {error}; {stdout}"))
}

fn assert_workers_failure(root: &std::path::Path, arguments: &[&str], expected: &str) {
    let output = workers_output(root, arguments);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "workers command unexpectedly succeeded: {arguments:?}; stdout: {stdout}"
    );
    assert!(
        stderr.contains(expected),
        "missing {expected:?} in stderr for {arguments:?}: {stderr}"
    );
}

fn workers_fixture() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let first = root.join("2026-09-24-a");
    worker_report::write(
        &first.join("status.json"),
        &json!({"outcome": "completed"}).to_string(),
    );
    worker_report::event_offsets(
        &first.join("events.jsonl"),
        &[
            worker_report::command_event("command-1", 0, "completed"),
            worker_report::command_event("command-2", 2, "failed"),
        ],
    );
    worker_report::write(
        &root.join("2026-09-24-b").join("status.json"),
        &json!({"outcome": "failed"}).to_string(),
    );
    directory
}

/// ORACLE-CLI-01: `workers list|events` limit bounds, `show|events|detail`
/// character bounds, byte cursors, and corrupt JSONL accounting.
#[test]
fn oracle_cli_01_workers_limits_cursors_and_corrupt_jsonl() {
    let directory = workers_fixture();
    let root = directory.path();

    // --limit 0 and 101 are rejected; 1 and 100 are accepted.
    assert_workers_failure(root, &["list", "--limit", "0"], "must be between 1 and 100");
    let one = workers_json(root, &["list", "--limit", "1"]);
    assert_eq!(one["runs"].as_array().unwrap().len(), 1);
    let hundred = workers_json(root, &["list", "--limit", "100"]);
    assert_eq!(hundred["runs"].as_array().unwrap().len(), 2);
    assert_workers_failure(
        root,
        &["list", "--limit", "101"],
        "must be between 1 and 100",
    );
    assert_workers_failure(
        root,
        &["events", "2026-09-24-a", "--limit", "0"],
        "must be between 1 and 100",
    );
    assert_workers_failure(
        root,
        &["events", "2026-09-24-a", "--limit", "101"],
        "must be between 1 and 100",
    );

    // --max-chars 0 and 16001 are rejected; 1 and 16000 are accepted.
    assert_workers_failure(
        root,
        &["show", "latest", "--max-chars", "0"],
        "must be between 1 and 16000",
    );
    workers_json(root, &["show", "latest", "--max-chars", "1"]);
    workers_json(root, &["show", "latest", "--max-chars", "16000"]);
    assert_workers_failure(
        root,
        &["show", "latest", "--max-chars", "16001"],
        "must be between 1 and 16000",
    );
    assert_workers_failure(
        root,
        &["events", "2026-09-24-a", "--max-chars", "0"],
        "must be between 1 and 16000",
    );
    workers_json(root, &["events", "2026-09-24-a", "--max-chars", "1"]);
    workers_json(root, &["events", "2026-09-24-a", "--max-chars", "16000"]);
    assert_workers_failure(
        root,
        &["events", "2026-09-24-a", "--max-chars", "16001"],
        "must be between 1 and 16000",
    );

    // Cursor 0 pages from the start; the EOF cursor is accepted and empty;
    // u64::MAX and a mid-record cursor are rejected loudly.
    let first_page = workers_json(
        root,
        &["events", "2026-09-24-a", "--after", "0", "--limit", "1"],
    );
    assert_eq!(first_page["events"].as_array().unwrap().len(), 1);
    assert_eq!(first_page["has_more"], true);
    let trace_bytes = std::fs::metadata(root.join("2026-09-24-a/events.jsonl"))
        .unwrap()
        .len();
    let eof = workers_json(
        root,
        &[
            "events",
            "2026-09-24-a",
            "--after",
            &trace_bytes.to_string(),
        ],
    );
    assert!(eof["events"].as_array().unwrap().is_empty());
    assert_eq!(eof["next_cursor"].as_u64(), Some(trace_bytes));
    assert_eq!(eof["has_more"], false);
    assert_workers_failure(
        root,
        &["events", "2026-09-24-a", "--after", "18446744073709551615"],
        "exceeds worker stream snapshot size",
    );

    let mid_record = trace_bytes
        .checked_sub(1)
        .expect("worker event trace must contain at least one byte")
        .to_string();
    assert_workers_failure(
        root,
        &["events", "2026-09-24-a", "--after", &mid_record],
        "is not immediately after LF",
    );

    // detail addresses one exact event by its byte cursor and rejects an
    // invalid cursor.
    let page = workers_json(root, &["events", "2026-09-24-a", "--limit", "2"]);
    let cursor = page["events"][1]["cursor"].as_u64().unwrap();
    let detail = workers_json(
        root,
        &[
            "detail",
            "2026-09-24-a",
            &cursor.to_string(),
            "--max-chars",
            "16000",
        ],
    );
    assert_eq!(detail["item_id"], "command-2");
    assert_workers_failure(
        root,
        &["detail", "2026-09-24-a", "18446744073709551615"],
        "no complete event at that cursor",
    );

    // Corrupt JSONL is accounted and scanning resumes at the next record.
    let corrupt_root = root.join("2026-09-24-c");
    worker_report::write(&corrupt_root.join("events.jsonl"), "not-json\n");
    worker_report::write(
        &corrupt_root.join("status.json"),
        &json!({"outcome": "completed"}).to_string(),
    );
    worker_report::event_offsets(
        &corrupt_root.join("events.jsonl"),
        &[worker_report::command_event("command-3", 0, "completed")],
    );
    let corrupt = workers_json(root, &["events", "2026-09-24-c", "--limit", "100"]);
    assert_eq!(corrupt["trace"]["malformed_lines"], 1);
    assert_eq!(corrupt["events"].as_array().unwrap().len(), 1);
    assert_eq!(corrupt["events"][0]["item_id"], "command-3");
}

/// ORACLE-CLI-02: `status --liveness-only` succeeds without credentials,
/// while an authenticated probe without a key fails with actionable guidance.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oracle_cli_02_status_distinguishes_liveness_from_authenticated_checks() {
    if support::skip_if_localhost_bind_unavailable(
        "oracle_cli_02_status_distinguishes_liveness_from_authenticated_checks",
    ) {
        return;
    }
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/v1/latencies", get(|| async { StatusCode::UNAUTHORIZED }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let directory = tempfile::tempdir().unwrap();
    let liveness = isolated_command(directory.path())
        .args([
            "status",
            "--host",
            "127.0.0.1",
            "--port",
            &addr.port().to_string(),
            "--liveness-only",
        ])
        .output()
        .expect("run ccr-rust status --liveness-only");
    assert!(
        liveness.status.success(),
        "liveness-only status failed: {}",
        String::from_utf8_lossy(&liveness.stderr)
    );
    assert!(
        String::from_utf8_lossy(&liveness.stdout).contains("liveness only"),
        "liveness-only output missing marker: {}",
        String::from_utf8_lossy(&liveness.stdout)
    );

    let authenticated = isolated_command(directory.path())
        .args([
            "status",
            "--host",
            "127.0.0.1",
            "--port",
            &addr.port().to_string(),
        ])
        .output()
        .expect("run ccr-rust status");
    assert!(
        !authenticated.status.success(),
        "authenticated status unexpectedly succeeded"
    );
    let stderr = String::from_utf8_lossy(&authenticated.stderr);
    for guidance in ["CCR_CLIENT_API_KEY", "--client-api-key", "--liveness-only"] {
        assert!(
            stderr.contains(guidance),
            "missing {guidance:?} in: {stderr}"
        );
    }
}

/// ORACLE-CLI-03: documented compression aliases map deterministically and
/// never drop catalog entries.
#[test]
fn oracle_cli_03_compression_aliases_are_deterministic() {
    let mut catalog = ToolCatalog::default();
    let tool = |name: &str| McpTool {
        name: name.to_string(),
        description: "word ".repeat(200),
        inputSchema: json!({"type": "object"}),
    };
    catalog.add_backend_tools(0, vec![tool("keep-one"), tool("keep-two")]);

    let medium = catalog.compress("medium");
    let light = catalog.compress("light");
    assert_eq!(medium.len(), 2);
    assert_eq!(medium[0].description, light[0].description);
    assert_eq!(medium[0].description.chars().count(), 256);

    for alias in ["minimal", "min", "high", "aggressive"] {
        let compressed = catalog.compress(alias);
        assert_eq!(compressed.len(), 2, "alias {alias} dropped entries");
        assert!(
            compressed.iter().all(|tool| tool.description.is_empty()),
            "alias {alias} did not clear descriptions"
        );
    }

    let none = catalog.compress("none");
    assert_eq!(none.len(), 2);
    assert!(none.iter().all(|tool| tool.description.is_empty()));
    assert!(none.iter().all(|tool| tool.inputSchema == json!({})));

    // Negative control: an unknown level is not silently treated as a
    // destructive alias; the catalog passes through unchanged.
    let unknown = catalog.compress("not-a-level");
    assert_eq!(unknown[0].description, "word ".repeat(200));
}

fn anthropic_json_summary(body: &Value) -> ResponseSummary {
    let mut content = String::new();
    let mut tools = Vec::new();
    let blocks = body["content"]
        .as_array()
        .expect("Anthropic response content is not an array");
    for block in blocks {
        match block["type"]
            .as_str()
            .expect("Anthropic content block type is not a string")
        {
            "text" => content.push_str(
                block["text"]
                    .as_str()
                    .expect("Anthropic text block is not a string"),
            ),
            "tool_use" => tools.push((
                block["id"]
                    .as_str()
                    .expect("Anthropic tool_use id is not a string")
                    .to_string(),
                block["name"]
                    .as_str()
                    .expect("Anthropic tool_use name is not a string")
                    .to_string(),
                block["input"].clone(),
            )),
            other => panic!("unexpected Anthropic content block type: {other}"),
        }
    }
    (
        content,
        tools,
        (
            body["usage"]["input_tokens"]
                .as_u64()
                .expect("Anthropic usage.input_tokens is not a u64"),
            body["usage"]["output_tokens"]
                .as_u64()
                .expect("Anthropic usage.output_tokens is not a u64"),
        ),
    )
}

fn anthropic_stream_summary(body: &str) -> ResponseSummary {
    let mut content = String::new();
    let mut tools: std::collections::BTreeMap<usize, (String, String, String)> =
        std::collections::BTreeMap::new();
    let mut usage = (0, 0);
    for payload in sse_payloads(body) {
        let value = serde_json::from_str::<Value>(payload)
            .expect("Anthropic stream contained a malformed JSON payload");
        match value["type"]
            .as_str()
            .expect("Anthropic stream event type is not a string")
        {
            "content_block_start" if value["content_block"]["type"] == "tool_use" => {
                let index = value["index"]
                    .as_u64()
                    .expect("Anthropic stream content_block_start index is not a u64")
                    as usize;
                let entry = tools.entry(index).or_default();
                entry.0 = value["content_block"]["id"]
                    .as_str()
                    .expect("Anthropic stream tool_use id is not a string")
                    .to_string();
                entry.1 = value["content_block"]["name"]
                    .as_str()
                    .expect("Anthropic stream tool_use name is not a string")
                    .to_string();
            }
            "content_block_delta" if value["delta"]["type"] == "text_delta" => {
                content.push_str(
                    value["delta"]["text"]
                        .as_str()
                        .expect("Anthropic stream text_delta is not a string"),
                );
            }
            "content_block_delta" if value["delta"]["type"] == "input_json_delta" => {
                let index = value["index"]
                    .as_u64()
                    .expect("Anthropic stream input_json_delta index is not a u64")
                    as usize;
                tools.entry(index).or_default().2.push_str(
                    value["delta"]["partial_json"]
                        .as_str()
                        .expect("Anthropic stream partial_json is not a string"),
                );
            }
            "message_delta" => {
                let reported = value["usage"]
                    .as_object()
                    .expect("Anthropic message_delta usage is not an object");
                usage = (
                    reported["input_tokens"]
                        .as_u64()
                        .expect("Anthropic stream usage.input_tokens is not a u64"),
                    reported["output_tokens"]
                        .as_u64()
                        .expect("Anthropic stream usage.output_tokens is not a u64"),
                );
            }
            _ => {}
        }
    }
    let tools = tools
        .into_values()
        .map(|(id, name, arguments)| {
            (
                id,
                name,
                serde_json::from_str(&arguments)
                    .expect("Anthropic stream tool arguments are not valid JSON"),
            )
        })
        .collect();
    (content, tools, usage)
}
