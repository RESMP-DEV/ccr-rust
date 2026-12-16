// SPDX-License-Identifier: AGPL-3.0-or-later
//! Translated OpenAI streaming pump tests.

use super::*;
use axum::body::Body;
use axum::response::Response;
use futures::StreamExt;

#[tokio::test]
async fn translated_live_stream_preserves_usage_token_details() {
    let first = serde_json::json!({
        "id": "chatcmpl-usage-details",
        "object": "chat.completion.chunk",
        "created": 42,
        "model": "test-model",
        "choices": [{
            "index": 0,
            "delta": {"content": "ok"},
            "finish_reason": "stop"
        }]
    });
    let usage = serde_json::json!({
        "id": "chatcmpl-usage-details",
        "object": "chat.completion.chunk",
        "created": 42,
        "model": "test-model",
        "choices": [],
        "usage": {
            "prompt_tokens": 12,
            "completion_tokens": 7,
            "total_tokens": 19,
            "prompt_tokens_details": {"cached_tokens": 5},
            "completion_tokens_details": {"reasoning_tokens": 3}
        }
    });
    let payload = format!("data: {first}\n\ndata: {usage}\n\ndata: [DONE]\n\n");
    let byte_stream: BoxByteStream =
        Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(payload),
        )]));

    let response =
        stream_response_translated(byte_stream, 8, None, "test-model", TransformerChain::new())
            .await;
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    let usage = body
        .split("\n\n")
        .filter_map(|frame| {
            frame
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .and_then(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        })
        .find(|event| event["type"] == "message_delta")
        .and_then(|event| event.get("usage").cloned())
        .expect("message_delta should carry structured usage");

    assert_eq!(usage["input_tokens"], 12);
    assert_eq!(usage["output_tokens"], 7);
    assert_eq!(usage["cache_read_input_tokens"], 5);
    assert_eq!(usage["reasoning_tokens"], 3);
}

#[tokio::test]
async fn truncated_openai_stream_is_not_a_route_success() {
    let tracker = std::sync::Arc::new(crate::ratelimit::RateLimitTracker::new());
    tracker.record_429("provider,model", Some(std::time::Duration::from_secs(30)));
    let (context, _admission) = tracked_context(&tracker);
    let payload = r#"data: {"id":"partial","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"partial"},"finish_reason":null}]}
"#;
    let byte_stream: BoxByteStream =
        Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(payload),
        )]));

    let response = stream_response_translated(
        byte_stream,
        8,
        Some(context),
        "model",
        TransformerChain::new(),
    )
    .await;
    let _ = axum::body::to_bytes(response.into_body(), 1024 * 1024).await;

    assert!(tracker.has_backoff("provider,model"));
}

#[tokio::test]
async fn terminal_openai_stream_clears_route_backoff() {
    let tracker = std::sync::Arc::new(crate::ratelimit::RateLimitTracker::new());
    tracker.record_429("provider,model", Some(std::time::Duration::from_secs(30)));
    let (context, _admission) = tracked_context(&tracker);
    let payload = r#"data: {"id":"done","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: [DONE]

"#;
    let byte_stream: BoxByteStream =
        Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(payload),
        )]));

    let response = stream_response_translated(
        byte_stream,
        8,
        Some(context),
        "model",
        TransformerChain::new(),
    )
    .await;
    let _ = axum::body::to_bytes(response.into_body(), 1024 * 1024).await;

    assert!(!tracker.has_backoff("provider,model"));
}

#[tokio::test]
async fn flush_recovers_final_openai_tool_call_without_blank_line() {
    let final_chunk = serde_json::json!({
        "id": "chatcmpl-flush",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "m",
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call_flush",
                    "type": "function",
                    "function": {
                        "name": "get_weather",
                        "arguments": "{\"city\":\"Paris\"}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });
    // The data line is complete, but the blank-line separator never arrives.
    let payload = format!("data: {final_chunk}\n");
    let byte_stream: BoxByteStream =
        Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(payload),
        )]));

    let response =
        stream_response_translated(byte_stream, 8, None, "model", TransformerChain::new()).await;
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    let events: Vec<serde_json::Value> = body
        .split("\n\n")
        .filter_map(|frame| {
            frame
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .and_then(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        })
        .collect();

    let partial_json = events
        .iter()
        .find_map(|event| {
            event
                .get("delta")
                .and_then(|delta| delta.get("partial_json"))
                .and_then(|value| value.as_str())
        })
        .expect("flushed tool-call delta should be forwarded");
    assert_eq!(partial_json, "{\"city\":\"Paris\"}");

    let stop_reason = events
        .iter()
        .find(|event| event["type"] == "message_delta")
        .and_then(|event| event["delta"]["stop_reason"].as_str())
        .expect("flushed finish_reason should set stop_reason");
    assert_eq!(stop_reason, "tool_use");
}

#[tokio::test]
async fn json_to_sse_rewrite_removes_stale_entity_headers() {
    let payload = serde_json::json!({
        "id": "msg_test",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "ok"}],
        "model": "test-model",
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 1, "output_tokens": 1}
    });
    let mut response = Response::new(Body::from(payload.to_string()));
    for (name, value) in [
        (axum::http::header::CONTENT_LENGTH, "10"),
        (axum::http::header::CONTENT_ENCODING, "gzip"),
        (axum::http::header::TRANSFER_ENCODING, "chunked"),
        (axum::http::header::ETAG, "\"old\""),
        (
            axum::http::header::LAST_MODIFIED,
            "Fri, 01 Aug 2025 00:00:00 GMT",
        ),
    ] {
        response
            .headers_mut()
            .insert(name, axum::http::HeaderValue::from_str(value).unwrap());
    }

    let rewritten = wrap_json_response_as_sse(response, false).await;

    assert_eq!(
        rewritten.headers().get(axum::http::header::CONTENT_TYPE),
        Some(&axum::http::HeaderValue::from_static("text/event-stream"))
    );
    for name in [
        axum::http::header::CONTENT_LENGTH,
        axum::http::header::CONTENT_ENCODING,
        axum::http::header::TRANSFER_ENCODING,
        axum::http::header::ETAG,
        axum::http::header::LAST_MODIFIED,
    ] {
        assert!(rewritten.headers().get(name).is_none());
    }
}

#[tokio::test]
async fn idle_timeout_flushes_the_pending_final_frame() {
    // The upstream sends a complete data line but never the blank-line
    // separator, then goes silent. `push` only releases blank-line
    // terminated frames, so the idle-timeout branch must flush the
    // pending tail instead of dropping it.
    let payload = "data: {\"id\":\"idle-flush\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"tail\"},\"finish_reason\":null}]}\n";
    let tracker = std::sync::Arc::new(crate::ratelimit::RateLimitTracker::new());
    let context = context_with_idle(&tracker, std::time::Duration::from_millis(50));

    let response = stream_response_translated(
        hanging_stream(payload),
        8,
        Some(context),
        "model",
        TransformerChain::new(),
    )
    .await;
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();

    assert!(
        body.contains("tail"),
        "the pending final frame must be flushed on idle timeout: {body}"
    );
    assert!(
        body.contains("timeout_error"),
        "the idle timeout must still be reported: {body}"
    );
    assert!(
        body.contains("\"type\":\"content_block_stop\""),
        "open content blocks must be closed on idle timeout: {body}"
    );
    assert!(
        !body.contains("event: message_stop"),
        "an idle timeout must not emit a success terminal: {body}"
    );
}

#[tokio::test]
async fn upstream_read_error_flushes_the_pending_frame_before_the_error() {
    // The upstream sends a complete data line without the blank-line
    // separator and then fails. The pending tail must reach the client
    // before the transport error.
    let payload = "data: {\"id\":\"read-error\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"tail\"},\"finish_reason\":null}]}\n";
    let error = reqwest::Client::builder()
        .build()
        .expect("http client")
        .get("http://[::1")
        .send()
        .await
        .expect_err("an unparsable URL fails without touching the network");
    let byte_stream: BoxByteStream = Box::pin(futures::stream::iter([
        Ok(Bytes::from(payload)),
        Err(error),
    ]));

    let response =
        stream_response_translated(byte_stream, 8, None, "model", TransformerChain::new()).await;
    let mut body_before_error = String::new();
    let mut body_after_error = String::new();
    let mut saw_error = false;
    let drained = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut stream = response.into_body().into_data_stream();
        while let Some(item) = stream.next().await {
            match item {
                Ok(bytes) => {
                    let chunk = String::from_utf8_lossy(&bytes);
                    if saw_error {
                        body_after_error.push_str(&chunk);
                    } else {
                        body_before_error.push_str(&chunk);
                    }
                }
                Err(_) => saw_error = true,
            }
        }
    })
    .await
    .is_ok();

    assert!(drained, "the body must close after the transport error");
    assert!(saw_error, "the transport error must still reach the client");
    assert!(
        body_before_error.contains("tail"),
        "the pending final frame must be flushed before the transport error: {body_before_error}"
    );
    assert!(
        !body_before_error.contains("event: message_stop"),
        "no successful terminal before a transport error: {body_before_error}"
    );
    assert!(
        body_before_error.contains("event: content_block_stop"),
        "open blocks must close before the transport error: {body_before_error}"
    );
    assert!(
        !body_after_error.contains("event: message_stop"),
        "no successful terminal after a transport error: {body_after_error}"
    );
}

#[tokio::test]
async fn truncated_tool_arguments_do_not_clear_route_backoff() {
    // A clean transport EOF with a finish reason but cut tool arguments is
    // not a route success: the client gets an error, and the 429 backoff must
    // survive.
    // The arguments value decodes to `{"path":"a.txt","content":"abc` (the
    // string and object are unterminated), so it is invalid JSON even though
    // the enclosing chunk is well-formed.
    let payload = concat!(
        "data: {\"id\":\"trunc-success\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",",
        "\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_trunc\",\"type\":\"function\",",
        "\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\",\\\"content\\\":\\\"abc\"}}]},",
        "\"finish_reason\":\"tool_calls\"}]}\n\n"
    );
    let tracker = std::sync::Arc::new(crate::ratelimit::RateLimitTracker::new());
    tracker.record_429("provider,model", Some(std::time::Duration::from_secs(30)));
    let (context, _admission) = tracked_context(&tracker);
    let byte_stream: BoxByteStream =
        Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(payload),
        )]));

    let response = stream_response_translated(
        byte_stream,
        8,
        Some(context),
        "model",
        TransformerChain::new(),
    )
    .await;
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();

    assert!(
        body.contains("invalid_request_error"),
        "truncated arguments must be reported: {body}"
    );
    assert!(
        tracker.has_backoff("provider,model"),
        "truncated tool arguments must not count as a route success"
    );
}

#[tokio::test]
async fn a_stream_without_a_finish_reason_closes_blocks_and_reports_truncated_arguments() {
    // The upstream ends after a truncated tool argument and never sends a
    // finish reason.
    let payload = concat!(
            "data: {\"id\":\"trunc\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",",
            "\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"writing\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"trunc\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",",
            "\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_trunc\",\"type\":\"function\",",
            "\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\",\\\"content\\\":\\\"abc\"}}]},\"finish_reason\":null}]}\n\n"
        );
    let byte_stream: BoxByteStream =
        Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(payload),
        )]));

    let response =
        stream_response_translated(byte_stream, 8, None, "model", TransformerChain::new()).await;
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    let events: Vec<serde_json::Value> = body
        .split("\n\n")
        .filter_map(|frame| {
            frame
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .and_then(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        })
        .collect();

    // Every started block is closed exactly once.
    let stops: Vec<u64> = events
        .iter()
        .filter(|event| event["type"] == "content_block_stop")
        .filter_map(|event| event["index"].as_u64())
        .collect();
    assert_eq!(stops, vec![0, 1]);

    // The message never saw a finish reason, so it reports no stop reason.
    let message_delta = events
        .iter()
        .find(|event| event["type"] == "message_delta")
        .expect("message_delta");
    assert_eq!(
        message_delta["delta"]["stop_reason"],
        serde_json::Value::Null
    );

    // The truncated arguments are reported before the terminal
    // message_stop, so the client never reads a clean success.
    let error_position = events
        .iter()
        .position(|event| event["type"] == "error")
        .expect("truncated tool arguments must be reported");
    let stop_position = events
        .iter()
        .position(|event| event["type"] == "message_stop")
        .expect("terminal message_stop");
    assert!(
        error_position < stop_position,
        "the truncation error must precede the terminal message_stop"
    );
    assert!(
        events.iter().all(
            |event| event["type"] != "message_delta" || event["delta"]["stop_reason"].is_null()
        ),
        "no event may report a clean stop reason"
    );
    let error = &events[error_position];
    assert_eq!(error["error"]["type"], "invalid_request_error");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("truncated"),
        "the error must describe the truncation: {error}"
    );
}
