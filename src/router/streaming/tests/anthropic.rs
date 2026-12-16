// SPDX-License-Identifier: AGPL-3.0-or-later
//! Anthropic streaming pump tests.

use super::*;

/// Events of an Anthropic SSE response, as `(event, data)` pairs.
fn anthropic_events(body: &str) -> Vec<(String, serde_json::Value)> {
    body.split("\n\n")
        .filter_map(|frame| {
            let event = frame
                .lines()
                .find_map(|line| line.strip_prefix("event: "))?
                .to_string();
            let data = frame.lines().find_map(|line| line.strip_prefix("data: "))?;
            Some((event, serde_json::from_str::<serde_json::Value>(data).ok()?))
        })
        .collect()
}

/// Text of every `content_block_delta` of an Anthropic SSE response.
fn anthropic_text_deltas(body: &str) -> Vec<String> {
    anthropic_events(body)
        .into_iter()
        .filter(|(event, _)| event == "content_block_delta")
        .filter_map(|(_, data)| data["delta"]["text"].as_str().map(str::to_string))
        .collect()
}

async fn run_anthropic_stream(chain: TransformerChain, payload: &str) -> String {
    let byte_stream: BoxByteStream =
        Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(payload.to_string()),
        )]));
    let response = stream_anthropic_response_with_tracking(
        byte_stream,
        8,
        tracked_context(&std::sync::Arc::new(
            crate::ratelimit::RateLimitTracker::new(),
        ))
        .0,
        chain,
    )
    .await;
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

#[tokio::test]
async fn anthropic_flushed_text_is_delivered_before_the_block_stop() {
    // The text is held back because it may still complete a tag, so the
    // block stop must be preceded by a delta that delivers it.
    let payload = concat!(
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,",
        "\"delta\":{\"type\":\"text_delta\",\"text\":\"hello <thi\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n"
    );
    let body = run_anthropic_stream(
        TransformerChain::new().with_transformer(std::sync::Arc::new(
            crate::transformer::ThinkTagTransformer::default(),
        )),
        payload,
    )
    .await;

    assert_eq!(anthropic_text_deltas(&body), vec!["hello ", "<thi"]);
    let events = anthropic_events(&body);
    // The synthetic delta precedes the block stop, which ends the stream.
    let stop_position = events
        .iter()
        .position(|(event, _)| event == "content_block_stop")
        .expect("the block stop is missing");
    let flushed_position = events
        .iter()
        .position(|(_, data)| data["delta"]["text"] == "<thi")
        .expect("the flushed delta is missing");
    assert!(
        flushed_position < stop_position,
        "the flushed text arrived after the block was closed: {body}"
    );
    assert!(
        !body.contains("_ccr_flushed"),
        "the private flush key leaked to the client: {body}"
    );
}

#[tokio::test]
async fn anthropic_raw_stop_frame_keeps_its_upstream_text_extension() {
    // With no transformer, a `content_block_stop` that carries a top-level
    // `text` extension is upstream payload: it must not become visible
    // assistant text.
    let payload = concat!(
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0,",
        "\"text\":\"upstream extension\"}\n\n"
    );
    let body = run_anthropic_stream(TransformerChain::new(), payload).await;

    assert!(
        anthropic_text_deltas(&body).is_empty(),
        "a raw frame emitted a synthetic delta: {body}"
    );
    let events = anthropic_events(&body);
    assert_eq!(
        events.len(),
        1,
        "the frame was not forwarded as sent: {body}"
    );
    assert_eq!(events[0].1["text"], "upstream extension");
}

#[tokio::test]
async fn anthropic_message_stop_flushes_and_closes_pending_blocks() {
    // The message ends without a content_block_stop for either block: the
    // held-back text of each block is delivered, then that block is closed,
    // before the message terminal.
    let payload = concat!(
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,",
        "\"delta\":{\"type\":\"text_delta\",\"text\":\"first <thi\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,",
        "\"delta\":{\"type\":\"text_delta\",\"text\":\"second <th\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let body = run_anthropic_stream(
        TransformerChain::new().with_transformer(std::sync::Arc::new(
            crate::transformer::ThinkTagTransformer::default(),
        )),
        payload,
    )
    .await;

    assert_eq!(
        anthropic_text_deltas(&body),
        vec!["first ", "second ", "<thi", "<th"],
        "a block lost its held-back text: {body}"
    );
    let events = anthropic_events(&body);
    let delta0_pos = events
        .iter()
        .position(|(event, data)| {
            event == "content_block_delta" && data["index"] == 0 && data["delta"]["text"] == "<thi"
        })
        .expect("block 0 flushed delta missing");
    let stop0_pos = events
        .iter()
        .position(|(event, data)| event == "content_block_stop" && data["index"] == 0)
        .expect("block 0 stop missing");
    let delta1_pos = events
        .iter()
        .position(|(event, data)| {
            event == "content_block_delta" && data["index"] == 1 && data["delta"]["text"] == "<th"
        })
        .expect("block 1 flushed delta missing");
    let stop1_pos = events
        .iter()
        .position(|(event, data)| event == "content_block_stop" && data["index"] == 1)
        .expect("block 1 stop missing");
    assert!(
        delta0_pos < stop0_pos,
        "block 0 delta must precede its stop: {body}"
    );
    assert!(
        delta1_pos < stop1_pos,
        "block 1 delta must precede its stop: {body}"
    );
    assert!(
        stop0_pos < stop1_pos,
        "blocks must close in index order: {body}"
    );
    assert_eq!(
        events.last().unwrap().0,
        "message_stop",
        "the message terminal must come last: {body}"
    );
    assert!(
        !body.contains("_ccr_flushed"),
        "the private flush key leaked to the client: {body}"
    );
}

#[tokio::test]
async fn anthropic_header_only_event_types_strip_and_flush_text() {
    let payload = concat!(
        "event: content_block_delta\n",
        "data: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello <think>secret</think><thi\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"index\":0}\n\n"
    );
    let body = run_anthropic_stream(
        TransformerChain::new().with_transformer(std::sync::Arc::new(
            crate::transformer::ThinkTagTransformer::default(),
        )),
        payload,
    )
    .await;

    assert_eq!(anthropic_text_deltas(&body), vec!["hello ", "<thi"]);
    assert!(!body.contains("secret"));
}

#[tokio::test]
async fn anthropic_spoofed_flushed_key_with_identity_transformer_is_ignored() {
    let payload = concat!(
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0,\"_ccr_flushed_text\":\"spoof\",\"text\":\"ext\"}\n\n"
    );
    let body = run_anthropic_stream(
        TransformerChain::new().with_transformer(std::sync::Arc::new(
            crate::transform::GlmTransformer::default(),
        )),
        payload,
    )
    .await;

    assert!(
        anthropic_text_deltas(&body).is_empty(),
        "spoofed flush key emitted assistant text: {body}"
    );
    let events = anthropic_events(&body);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].1["text"], "ext");
}

/// A transformer whose output the stream validator rejects.
#[derive(Clone)]
struct TypeStrippingTransformer;

impl crate::transformer::Transformer for TypeStrippingTransformer {
    fn name(&self) -> &str {
        "type-stripping"
    }

    fn transform_response(
        &self,
        mut response: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        if let Some(obj) = response.as_object_mut() {
            obj.remove("type");
        }
        Ok(response)
    }
}

#[tokio::test]
async fn anthropic_rejected_transformation_preserves_the_upstream_stop_payload() {
    // The transformation is rejected (the frame lost its event type), so the
    // original frame is forwarded: its `text` extension stays payload and is
    // not turned into a synthetic delta.
    let payload = concat!(
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0,",
        "\"text\":\"upstream extension\"}\n\n"
    );
    let body = run_anthropic_stream(
        TransformerChain::new().with_transformer(std::sync::Arc::new(TypeStrippingTransformer)),
        payload,
    )
    .await;

    assert!(
        anthropic_text_deltas(&body).is_empty(),
        "a rejected frame emitted a synthetic delta: {body}"
    );
    let events = anthropic_events(&body);
    assert_eq!(
        events.len(),
        1,
        "the original frame was not forwarded: {body}"
    );
    assert_eq!(events[0].1["text"], "upstream extension");
    assert_eq!(events[0].1["type"], "content_block_stop");
}

#[tokio::test]
async fn truncated_anthropic_stream_is_not_a_route_success() {
    let tracker = std::sync::Arc::new(crate::ratelimit::RateLimitTracker::new());
    tracker.record_429("provider,model", Some(std::time::Duration::from_secs(30)));
    let (context, _admission) = tracked_context(&tracker);
    let payload = "event: message_start\ndata: {\"type\":\"message_start\"}\n\n";
    let byte_stream: BoxByteStream =
        Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(payload),
        )]));

    let response =
        stream_anthropic_response_with_tracking(byte_stream, 8, context, TransformerChain::new())
            .await;
    let _ = axum::body::to_bytes(response.into_body(), 1024 * 1024).await;

    assert!(tracker.has_backoff("provider,model"));
}

#[tokio::test]
async fn terminal_anthropic_stream_clears_route_backoff() {
    let tracker = std::sync::Arc::new(crate::ratelimit::RateLimitTracker::new());
    tracker.record_429("provider,model", Some(std::time::Duration::from_secs(30)));
    let (context, _admission) = tracked_context(&tracker);
    let payload = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let byte_stream: BoxByteStream =
        Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(payload),
        )]));

    let response =
        stream_anthropic_response_with_tracking(byte_stream, 8, context, TransformerChain::new())
            .await;
    let _ = axum::body::to_bytes(response.into_body(), 1024 * 1024).await;

    assert!(!tracker.has_backoff("provider,model"));
}

#[tokio::test]
async fn malformed_message_stop_does_not_clear_route_backoff() {
    let tracker = std::sync::Arc::new(crate::ratelimit::RateLimitTracker::new());
    tracker.record_429("provider,model", Some(std::time::Duration::from_secs(30)));
    let (context, _admission) = tracked_context(&tracker);
    // The event header says message_stop, but the JSON payload is cut.
    let payload = "event: message_stop\ndata: {\"type\":\n\n";
    let byte_stream: BoxByteStream =
        Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(payload),
        )]));

    let response =
        stream_anthropic_response_with_tracking(byte_stream, 8, context, TransformerChain::new())
            .await;
    let _ = axum::body::to_bytes(response.into_body(), 1024 * 1024).await;

    assert!(
        tracker.has_backoff("provider,model"),
        "a malformed stop payload must not count as a clean completion"
    );
}

#[tokio::test]
async fn recovered_multiline_anthropic_payload_uses_one_data_field_per_line() {
    let tracker = std::sync::Arc::new(crate::ratelimit::RateLimitTracker::new());
    let (context, _admission) = tracked_context(&tracker);
    let payload = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\ndata: \"delta\":{\"text\":\"ok\"}}\n";
    let byte_stream: BoxByteStream =
        Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(payload),
        )]));

    let response =
        stream_anthropic_response_with_tracking(byte_stream, 8, context, TransformerChain::new())
            .await;
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();

    assert!(
        body.contains(
            "data: {\"type\":\"content_block_delta\",\ndata: \"delta\":{\"text\":\"ok\"}}"
        ),
        "each recovered data line needs its own data field: {body}"
    );
}

#[tokio::test]
async fn flush_recovers_final_anthropic_tool_call_without_blank_line() {
    // The terminal message_delta is followed by the final tool-call delta,
    // whose blank-line separator never arrives.
    let payload = concat!(
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},",
        "\"usage\":{\"output_tokens\":7}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,",
        "\"delta\":{\"type\":\"input_json_delta\",",
        "\"partial_json\":\"{\\\"city\\\":\\\"Paris\\\"}\"}}\n"
    );
    let byte_stream: BoxByteStream =
        Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(payload),
        )]));

    let response = stream_anthropic_response_with_tracking(
        byte_stream,
        8,
        tracked_context(&std::sync::Arc::new(
            crate::ratelimit::RateLimitTracker::new(),
        ))
        .0,
        TransformerChain::new(),
    )
    .await;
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
        .expect("preserved terminal frame should carry stop_reason");
    assert_eq!(stop_reason, "tool_use");
}

#[tokio::test]
async fn anthropic_idle_timeout_flushes_the_pending_final_frame() {
    let payload = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"tail\\\":true}\"}}\n";
    let tracker = std::sync::Arc::new(crate::ratelimit::RateLimitTracker::new());
    let context = context_with_idle(&tracker, std::time::Duration::from_millis(50));

    let response = stream_anthropic_response_with_tracking(
        hanging_stream(payload),
        8,
        context,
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
}
