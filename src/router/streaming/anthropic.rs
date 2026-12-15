// SPDX-License-Identifier: AGPL-3.0-or-later
use super::super::types::*;
use super::{pump_sse_stream, send_sse_payload, send_stream_timeout_error, BoxByteStream, SsePump};
use crate::metrics::{
    record_cost, record_stream_terminal, record_throughput, record_ttft, record_usage,
    verify_token_usage, ActiveStreamGuard,
};
use crate::sse::{SseFrame, StreamVerifyCtx};
use crate::transformer::{FrameFlush, TransformerChain};
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use bytes::Bytes;
use futures::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tracing::warn;
/// Stream Anthropic protocol response with token tracking.
///
/// Parses Anthropic SSE events (`message_delta` with usage) to track tokens.
/// Used for Anthropic-protocol providers that may not return token counts.
pub async fn stream_anthropic_response_with_tracking(
    byte_stream: BoxByteStream,
    buffer_size: usize,
    mut verify_ctx: StreamVerifyCtx,
    chain: TransformerChain,
) -> Response {
    let chain = chain.fresh_for_stream();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(buffer_size);
    let tier_name = verify_ctx.tier_name.clone();
    let local_estimate = verify_ctx.local_estimate;
    let pricing = verify_ctx.pricing;
    let served_model = verify_ctx.served_model.clone();
    let frontend = verify_ctx.frontend;
    let active_stream_guard = ActiveStreamGuard::from_current_scope();
    let completion = crate::sse::take_stream_completion(verify_ctx.circuit_attempt.take());
    tokio::spawn(async move {
        let _active_stream_guard = active_stream_guard;
        let mut stream = byte_stream;
        let mut input_tokens: u64 = 0;
        let mut output_tokens: u64 = 0;
        let mut cache_read_tokens: u64 = 0;
        let mut cache_creation_tokens: u64 = 0;
        let mut reasoning_tokens: u64 = 0;
        let mut accumulated_content_len: usize = 0;
        // TTFT/throughput timing
        let stream_start = verify_ctx.stream_start;
        let idle_timeout = verify_ctx.stream_idle_timeout;
        let mut first_token_time: Option<std::time::Instant> = None;
        let mut last_token_time: Option<std::time::Instant> = None;
        let mut saw_message_stop = false;
        let mut pump = SsePump::new(idle_timeout, completion);

        pump_sse_stream! {
            pump: pump,
            stream: stream,
            tx: tx,
            tier_name: tier_name,
            frame: frame,
            forwarded: forwarded,
            disconnect_log: "Client disconnected, aborting Anthropic upstream",
            on_transport_error: {},
            after_transport_error: {},
            handle_frame: {
                let json_str = frame.data.trim();
                if json_str == "[DONE]" || json_str.is_empty() {
                    continue;
                }

                let parsed_event = serde_json::from_str::<serde_json::Value>(json_str).ok();
                let event_kind = parsed_event.as_ref().and_then(|event| {
                    event
                        .get("type")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                });
                // Empty frames were already skipped above, so only a payload
                // that parses as JSON can vouch for a clean stop.
                let stop_payload_valid = parsed_event.is_some();
                saw_message_stop |= frame.event.as_deref() == Some("message_stop")
                    && stop_payload_valid
                    || event_kind.as_deref() == Some("message_stop");
                // Parse usage: message_start uses `message.usage`, while
                // message_delta uses top-level `usage` (with cache splits on
                // some providers). Positive values win.
                if let Some(event) = parsed_event.as_ref() {
                    let usage_sources = [
                        event.get("usage"),
                        event.get("message").and_then(|m| m.get("usage")),
                    ];
                    for usage in usage_sources.into_iter().flatten() {
                        if let Some(input) = usage.get("input_tokens").and_then(|v| v.as_u64()) {
                            if input > 0 {
                                input_tokens = input;
                            }
                        }
                        if let Some(output) = usage.get("output_tokens").and_then(|v| v.as_u64()) {
                            if output > 0 {
                                output_tokens = output;
                            }
                        }
                        if let Some(read) = usage
                            .get("cache_read_input_tokens")
                            .and_then(|v| v.as_u64())
                        {
                            if read > 0 {
                                cache_read_tokens = read;
                            }
                        }
                        if let Some(creation) = usage
                            .get("cache_creation_input_tokens")
                            .and_then(|v| v.as_u64())
                        {
                            if creation > 0 {
                                cache_creation_tokens = creation;
                            }
                        }
                        let reported =
                            crate::router::usage_metrics::anthropic_reasoning_tokens(usage);
                        reasoning_tokens = reasoning_tokens.max(reported);
                    }
                    // Also track content length for estimation fallback
                    for field in ["delta", "content_block"] {
                        if let Some(text) = event
                            .get(field)
                            .and_then(|v| v.get("text"))
                            .and_then(|v| v.as_str())
                        {
                            if !text.is_empty() {
                                let now = std::time::Instant::now();
                                first_token_time.get_or_insert(now);
                                last_token_time = Some(now);
                                accumulated_content_len += text.len();
                            }
                        }
                    }
                }

                // Apply in-process response transformers if the chain is
                // not empty. External plugins are skipped per frame; see
                // `apply_frame_str_tracked_with_validator` for fallback
                // semantics. Use the SSE event name as fallback when the JSON
                // payload omits `type`.
                let event_hint = frame.event.as_deref();
                let original_has_type = event_kind.is_some();
                let (output_frame, flush, rollback) = chain
                    .apply_frame_str_tracked_with_validator(json_str, event_hint, |transformed| {
                        transformed
                            .get("type")
                            .and_then(serde_json::Value::as_str)
                            .is_some()
                            || (!original_has_type
                                && event_hint.is_some()
                                && transformed.is_object())
                    });
                let mut rollback = Some(rollback);

                // Reconstruct SSE frame. A transformer that accepted the
                // frame may have flushed text out-of-band in `flush`: deliver
                // that text as schema-valid events before the frame itself.
                // Upstream payload fields are never inspected or stripped.
                let flushed_events = flushed_events_from_flush(&output_frame, event_hint, &flush);
                let mut flush_failed = false;
                for event in &flushed_events {
                    if !send_sse_payload(&tx, Bytes::from(event.clone()), &mut pump).await {
                        flush_failed = true;
                        break;
                    }
                }
                if flush_failed {
                    if let Some(handle) = rollback.take() {
                        handle.rollback();
                    }
                    break;
                }

                // `to_sse_string` prefixes every line of a multi-line payload
                // with `data: `, so a recovered multi-line tool argument is
                // not silently truncated.
                let sse_data = SseFrame {
                    event: frame.event.clone(),
                    data: output_frame,
                }
                .to_sse_string();

                if !send_sse_payload(&tx, Bytes::from(sse_data), &mut pump).await {
                    if let Some(handle) = rollback.take() {
                        handle.rollback();
                    }
                    break;
                }
                drop(rollback);
                forwarded = true;
            },
        }

        if pump.ended_with_timeout {
            if let Some(c) = pump.completion.take() {
                c.finish_timeout();
            }
            record_stream_terminal(&tier_name, frontend, pump.terminal_outcome);
            send_stream_timeout_error(&tx, &tier_name, idle_timeout).await;
            return;
        }

        pump.upstream_completed_cleanly &= saw_message_stop;
        if pump.upstream_completed_cleanly {
            pump.terminal_outcome = "clean_end";
        }

        // Anthropic-style usage reports the uncached prompt slice in
        // input_tokens with cache reads and writes as separate fields.
        // Account the full prompt volume and keep the cache splits for
        // reporting and discounted cost estimation.
        let raw_prompt_tokens = input_tokens
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_creation_tokens);

        // Estimate tokens if provider returned zeros (some Anthropic-compatible APIs don't report usage)
        let final_input_tokens = if raw_prompt_tokens == 0 && local_estimate > 0 {
            warn!(
                tier = %tier_name,
                "Anthropic stream returned 0 input_tokens, using pre-request estimate: {}",
                local_estimate
            );
            local_estimate
        } else {
            raw_prompt_tokens
        };

        let final_output_tokens = if output_tokens == 0 && accumulated_content_len > 0 {
            let estimate = (accumulated_content_len / 4).max(1) as u64;
            warn!(
                tier = %tier_name,
                "Anthropic stream returned 0 output_tokens, estimated: {} (from {} chars)",
                estimate,
                accumulated_content_len
            );
            estimate
        } else {
            output_tokens
        };

        // Record usage. Drift verification receives the raw upstream value:
        // when the provider omitted usage (raw_prompt_tokens == 0) there is
        // nothing to compare, and passing the substituted estimate would
        // record a false 0% drift sample.
        record_usage(
            &tier_name,
            final_input_tokens,
            final_output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            Some(served_model.as_str()),
            reasoning_tokens,
        );
        verify_token_usage(&tier_name, local_estimate, raw_prompt_tokens);
        if let Some(cost) = pricing.and_then(|p| {
            p.estimate_request_cost_usd_with_cache(
                final_input_tokens
                    .saturating_sub(cache_read_tokens)
                    .saturating_sub(cache_creation_tokens),
                cache_read_tokens,
                cache_creation_tokens,
                final_output_tokens,
            )
        }) {
            record_cost(&tier_name, cost);
        }

        // Record TTFT and throughput metrics
        let ttft_secs = first_token_time
            .map(|ft| ft.duration_since(stream_start).as_secs_f64())
            .unwrap_or(0.0);
        if ttft_secs > 0.0 {
            record_ttft(&tier_name, ttft_secs);
        }
        if let (Some(ft), Some(lt)) = (first_token_time, last_token_time) {
            let gen_secs = lt.duration_since(ft).as_secs_f64();
            if gen_secs > 0.0 && final_output_tokens > 0 {
                record_throughput(&tier_name, final_output_tokens, gen_secs, ttft_secs);
            }
        }

        // Update rate limit state; a mid-stream upstream error or client
        // disconnect is not a success signal for the route.
        if pump.upstream_completed_cleanly {
            if let Some(permit) = verify_ctx.admission_permit.as_ref() {
                permit.record_success();
            }
            if let Some(ref tracker) = verify_ctx.ratelimit_tracker {
                let (remaining, reset_at) = verify_ctx.rate_limit_info.unwrap_or((None, None));
                tracker.record_success_if_current(
                    &verify_ctx.ratelimit_key,
                    verify_ctx.ratelimit_generation,
                    remaining,
                    reset_at,
                );
            }
        }
        if let Some(c) = pump.completion.take() {
            c.finish(pump.upstream_completed_cleanly);
        }
        record_stream_terminal(&tier_name, frontend, pump.terminal_outcome);
    });

    let body = Body::from_stream(ReceiverStream::new(rx));

    Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
        .header(axum::http::header::CACHE_CONTROL, "no-cache")
        .header(axum::http::header::CONNECTION, "keep-alive")
        .body(body)
        .unwrap()
}

// ============================================================================
// Pseudo-Streaming (non-streaming → SSE)
// ============================================================================

/// Emit a complete Anthropic response as a sequence of SSE events.
///
/// Used when `forceNonStreaming` is true but the client requested `stream: true`.
pub(super) fn emit_anthropic_sse_events(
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
pub(super) fn flushed_events_from_flush(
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
