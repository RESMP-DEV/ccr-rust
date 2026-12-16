// SPDX-License-Identifier: AGPL-3.0-or-later
//! Pseudo-streaming Anthropic event emission.
//!
//! Used when `forceNonStreaming` is true but the client requested
//! `stream: true`, and for out-of-band transformer flush events.

use crate::router::types::{AnthropicContentBlock, AnthropicResponse};
use crate::transformer::FrameFlush;

// ============================================================================
// Pseudo-Streaming (non-streaming → SSE)
// ============================================================================

/// Emit a complete Anthropic response as a sequence of SSE events.
///
/// Used when `forceNonStreaming` is true but the client requested `stream: true`.
pub(in crate::router::streaming) fn emit_anthropic_sse_events(
    resp: &AnthropicResponse,
    include_unsigned_reasoning: bool,
) -> Vec<String> {
    let mut events = Vec::new();
    let reasoning = include_unsigned_reasoning
        .then_some(resp.reasoning_content.as_deref())
        .flatten()
        .filter(|reasoning| !reasoning.trim().is_empty())
        .filter(|_| {
            !resp
                .content
                .iter()
                .any(|block| matches!(block, AnthropicContentBlock::Thinking { .. }))
        });
    let reasoning_offset = usize::from(reasoning.is_some());

    // message_start
    let mut start_usage = serde_json::json!({
        "input_tokens": resp.usage.input_tokens,
        "output_tokens": 0
    });
    if let Some(cached_tokens) = resp.usage.cache_read_input_tokens {
        start_usage["cache_read_input_tokens"] = serde_json::json!(cached_tokens);
    }
    if let Some(created_tokens) = resp.usage.cache_creation_input_tokens {
        start_usage["cache_creation_input_tokens"] = serde_json::json!(created_tokens);
    }
    let mut message = serde_json::json!({
        "id": resp.id,
        "type": "message",
        "role": "assistant",
        "content": [],
        "model": resp.model,
        "stop_reason": null,
        "stop_sequence": null,
        "usage": start_usage
    });
    if let Some(refusal) = &resp.refusal {
        message["refusal"] = serde_json::Value::String(refusal.clone());
    }
    if let Some(response_status) = &resp.response_status {
        message["response_status"] = serde_json::Value::String(response_status.clone());
    }
    if let Some(incomplete_details) = &resp.incomplete_details {
        message["incomplete_details"] = incomplete_details.clone();
    }
    let start_msg = serde_json::json!({
        "type": "message_start",
        "message": message
    });
    events.push(format!("event: message_start\ndata: {}\n\n", start_msg));

    if let Some(reasoning) = reasoning {
        let block_start = serde_json::json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "thinking", "thinking": ""}
        });
        let delta = serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "thinking_delta", "thinking": reasoning}
        });
        let block_stop = serde_json::json!({"type": "content_block_stop", "index": 0});
        events.push(format!(
            "event: content_block_start\ndata: {}\n\n",
            block_start
        ));
        events.push(format!("event: content_block_delta\ndata: {}\n\n", delta));
        events.push(format!(
            "event: content_block_stop\ndata: {}\n\n",
            block_stop
        ));
    }

    // Emit content blocks (text, tool_use, and thinking).
    for (content_idx, block) in resp.content.iter().enumerate() {
        let idx = content_idx + reasoning_offset;
        match block {
            AnthropicContentBlock::Text { text } => {
                // content_block_start
                let block_start = serde_json::json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": {"type": "text", "text": ""}
                });
                events.push(format!(
                    "event: content_block_start\ndata: {}\n\n",
                    block_start
                ));

                // content_block_delta
                let delta = serde_json::json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": {"type": "text_delta", "text": text}
                });
                events.push(format!("event: content_block_delta\ndata: {}\n\n", delta));
            }
            AnthropicContentBlock::ToolUse { id, name, input } => {
                // content_block_start (with tool metadata, empty input)
                let block_start = serde_json::json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": {
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": {}
                    }
                });
                events.push(format!(
                    "event: content_block_start\ndata: {}\n\n",
                    block_start
                ));

                // content_block_delta (full input as single input_json_delta)
                let input_json = serde_json::to_string(input).unwrap_or_default();
                let delta = serde_json::json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": {"type": "input_json_delta", "partial_json": input_json}
                });
                events.push(format!("event: content_block_delta\ndata: {}\n\n", delta));
            }
            AnthropicContentBlock::RedactedThinking { data } => {
                // Redacted thinking arrives whole and emits no deltas; only
                // the block start carries the opaque payload.
                let block_start = serde_json::json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": {"type": "redacted_thinking", "data": data}
                });
                events.push(format!(
                    "event: content_block_start\ndata: {}\n\n",
                    block_start
                ));
            }
            AnthropicContentBlock::Thinking {
                thinking,
                signature,
            } => {
                // content_block_start
                let block_start = serde_json::json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": {"type": "thinking", "thinking": ""}
                });
                events.push(format!(
                    "event: content_block_start\ndata: {}\n\n",
                    block_start
                ));

                // content_block_delta
                let delta = serde_json::json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": {"type": "thinking_delta", "thinking": thinking}
                });
                events.push(format!("event: content_block_delta\ndata: {}\n\n", delta));

                // signature_delta
                let sig_delta = serde_json::json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": {"type": "signature_delta", "signature": signature}
                });
                events.push(format!(
                    "event: content_block_delta\ndata: {}\n\n",
                    sig_delta
                ));
            }
        }

        // content_block_stop (common to all block types)
        let stop = serde_json::json!({"type": "content_block_stop", "index": idx});
        events.push(format!("event: content_block_stop\ndata: {}\n\n", stop));
    }

    // message_delta
    let mut delta_usage = serde_json::json!({
        "output_tokens": resp.usage.output_tokens
    });
    if let Some(reasoning_tokens) = resp.usage.reasoning_tokens {
        delta_usage["reasoning_tokens"] = serde_json::json!(reasoning_tokens);
    }
    let msg_delta = serde_json::json!({
        "type": "message_delta",
        "delta": {
            "stop_reason": resp.stop_reason,
            "stop_sequence": null
        },
        "usage": delta_usage
    });
    events.push(format!("event: message_delta\ndata: {}\n\n", msg_delta));

    let message_stop = serde_json::json!({"type": "message_stop"});
    events.push(format!("event: message_stop\ndata: {}\n\n", message_stop));

    events
}

/// Build the SSE payload of a text delta for one content block.
fn flushed_text_delta_event(index: u64, text: &str) -> String {
    format!(
        "event: content_block_delta\ndata: {}\n\n",
        serde_json::json!({
            "type": "content_block_delta",
            "index": index,
            "delta": {"type": "text_delta", "text": text}
        })
    )
}

/// Build the SSE payload that closes one content block.
fn flushed_block_stop_event(index: u64) -> String {
    format!(
        "event: content_block_stop\ndata: {}\n\n",
        serde_json::json!({"type": "content_block_stop", "index": index})
    )
}

/// Convert out-of-band [`FrameFlush`] metadata produced by an accepted
/// transformer chain into the SSE events that must precede `json_str`.
///
/// Flush metadata lives outside the JSON payload, so an upstream frame that
/// happens to carry a `text` or reserved extension key is forwarded verbatim
/// and never turned into synthetic assistant output.
pub(in crate::router::streaming) fn flushed_events_from_flush(
    json_str: &str,
    event_hint: Option<&str>,
    flush: &FrameFlush,
) -> Vec<String> {
    if flush.is_empty() {
        return Vec::new();
    }
    let parsed = serde_json::from_str::<serde_json::Value>(json_str).ok();
    let frame_type = parsed
        .as_ref()
        .and_then(|v| v.get("type"))
        .and_then(serde_json::Value::as_str)
        .or(event_hint);
    let index = parsed
        .as_ref()
        .and_then(|v| v.get("index"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);

    let mut events = Vec::new();
    match frame_type {
        Some("content_block_stop") => {
            if let Some(text) = flush.block_text.as_deref().filter(|t| !t.is_empty()) {
                events.push(flushed_text_delta_event(index, text));
            }
        }
        Some("message_stop") => {
            // The message ended before these blocks were closed: deliver the
            // flushed text of every block, then close that block, before the
            // message terminal.
            for block in &flush.pending_blocks {
                if !block.text.is_empty() {
                    events.push(flushed_text_delta_event(block.index, &block.text));
                }
                events.push(flushed_block_stop_event(block.index));
            }
        }
        _ => {}
    }
    events
}

#[cfg(test)]
mod tests {
    use super::flushed_events_from_flush;
    use crate::transformer::{FlushedTextBlock, FrameFlush};

    #[test]
    fn flushed_text_at_a_block_stop_emits_a_delta() {
        let stop = serde_json::json!({
            "type": "content_block_stop",
            "index": 2
        })
        .to_string();
        let flush = FrameFlush {
            block_text: Some("<thi".to_string()),
            pending_blocks: Vec::new(),
        };

        let events = flushed_events_from_flush(&stop, None, &flush);
        assert_eq!(events.len(), 1, "one delta must be emitted");
        assert_eq!(
            events[0],
            "event: content_block_delta\ndata: {\"delta\":{\"text\":\"<thi\",\"type\":\"text_delta\"},\"index\":2,\"type\":\"content_block_delta\"}\n\n"
        );
    }

    #[test]
    fn flushed_text_at_a_header_only_block_stop_emits_a_delta() {
        let stop = serde_json::json!({"index": 3}).to_string();
        let flush = FrameFlush {
            block_text: Some("<thi".to_string()),
            pending_blocks: Vec::new(),
        };

        let events = flushed_events_from_flush(&stop, Some("content_block_stop"), &flush);
        assert_eq!(events.len(), 1);
        assert!(events[0].contains("\"index\":3") && events[0].contains("<thi"));
    }

    #[test]
    fn a_raw_stop_frame_with_reserved_or_text_fields_emits_nothing_when_flush_is_empty() {
        let stop = serde_json::json!({
            "type": "content_block_stop",
            "index": 0,
            "text": "upstream extension",
            "_ccr_flushed_text": "spoofed"
        })
        .to_string();

        let events = flushed_events_from_flush(&stop, None, &FrameFlush::default());
        assert!(events.is_empty(), "a raw frame emitted a synthetic delta");
    }

    #[test]
    fn flushed_blocks_at_a_message_stop_close_every_block() {
        let stop = serde_json::json!({"type": "message_stop"}).to_string();
        let flush = FrameFlush {
            block_text: None,
            pending_blocks: vec![
                FlushedTextBlock {
                    index: 0,
                    text: "<thi".to_string(),
                },
                FlushedTextBlock {
                    index: 1,
                    text: "<th".to_string(),
                },
            ],
        };

        let events = flushed_events_from_flush(&stop, None, &flush);
        assert_eq!(events.len(), 4, "a delta and a stop per block: {events:?}");
        assert!(events[0].contains("\"index\":0") && events[0].contains("<thi"));
        assert!(
            events[1].starts_with("event: content_block_stop") && events[1].contains("\"index\":0")
        );
        assert!(events[2].contains("\"index\":1") && events[2].contains("<th"));
        assert!(
            events[3].starts_with("event: content_block_stop") && events[3].contains("\"index\":1")
        );
    }

    #[test]
    fn a_message_stop_never_emits_a_delta_for_an_empty_flush() {
        let stop = serde_json::json!({"type": "message_stop"}).to_string();

        let events = flushed_events_from_flush(&stop, None, &FrameFlush::default());
        assert!(events.is_empty());
    }
}
