// SPDX-License-Identifier: AGPL-3.0-or-later
use super::super::types::*;
use super::{pump_sse_stream, send_sse_payload, send_stream_timeout_error, BoxByteStream, SsePump};
use crate::metrics::{
    record_cost, record_throughput, record_ttft, record_usage, verify_token_usage,
    ActiveStreamGuard,
};
use crate::sse::{SseFrame, StreamVerifyCtx};
use crate::transformer::{TransformerChain, FLUSHED_BLOCKS_KEY, FLUSHED_TEXT_KEY};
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

                // Parse Anthropic SSE events to extract usage.
                // message_start reports usage under
                // `message.usage` (input plus cache splits);
                // message_delta reports a top-level `usage`
                // (cumulative output, and input or cache fields
                // on some providers). Positive values win so a
                // later event never zeroes an earlier report.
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
                // `apply_frame_str` for the on_error fallback semantics.
                let output_frame = chain.apply_frame_str(json_str, |frame| {
                    frame
                        .get("type")
                        .and_then(serde_json::Value::as_str)
                        .is_some()
                });

                // Reconstruct SSE frame. A transformer that accepted the
                // frame may have flushed text it held back: deliver that text
                // as a schema-valid content_block_delta before the frame that
                // ends the block. A raw upstream frame (empty chain, or a
                // rejected transformation) carries no flush key, so its
                // payload is forwarded unchanged.
                let (flushed_events, clean_frame) = if output_frame != json_str {
                    split_flushed_anthropic_frame(&output_frame)
                } else {
                    (Vec::new(), output_frame)
                };
                let mut flush_failed = false;
                for event in &flushed_events {
                    if !send_sse_payload(&tx, Bytes::from(event.clone()), &mut pump).await {
                        flush_failed = true;
                        break;
                    }
                }
                if flush_failed {
                    break;
                }

                // `to_sse_string` prefixes every line of a multi-line payload
                // with `data: `, so a recovered multi-line tool argument is
                // not silently truncated.
                let sse_data = SseFrame {
                    event: frame.event.clone(),
                    data: clean_frame,
                }
                .to_sse_string();

                if !send_sse_payload(&tx, Bytes::from(sse_data), &mut pump).await {
                    break;
                }
                forwarded = true;
            },
        }

        if pump.ended_with_timeout {
            if let Some(c) = pump.completion.take() {
                c.finish_timeout();
            }
            send_stream_timeout_error(&tx, &tier_name, idle_timeout).await;
            return;
        }

        pump.upstream_completed_cleanly &= saw_message_stop;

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

/// Split a frame a transformer extended with flushed text into the events
/// that must precede it and the frame without the private flush keys.
///
/// Only a transformer that accepted the frame sets
/// [`FLUSHED_TEXT_KEY`] or [`FLUSHED_BLOCKS_KEY`], so a raw upstream frame
/// that carries a `text` field is never turned into visible assistant text.
pub(super) fn split_flushed_anthropic_frame(json_str: &str) -> (Vec<String>, String) {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(json_str) else {
        return (Vec::new(), json_str.to_string());
    };
    let Some(obj) = value.as_object_mut() else {
        return (Vec::new(), json_str.to_string());
    };
    let frame_type = obj
        .get("type")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let index = obj
        .get("index")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let flushed_text = obj.remove(FLUSHED_TEXT_KEY);
    let flushed_blocks = obj.remove(FLUSHED_BLOCKS_KEY);
    if flushed_text.is_none() && flushed_blocks.is_none() {
        return (Vec::new(), json_str.to_string());
    }
    let clean_frame = serde_json::to_string(&value).unwrap_or_else(|_| json_str.to_string());

    let mut events = Vec::new();
    match frame_type.as_deref() {
        Some("content_block_stop") => {
            if let Some(text) = flushed_text
                .as_ref()
                .and_then(serde_json::Value::as_str)
                .filter(|text| !text.is_empty())
            {
                events.push(flushed_text_delta_event(index, text));
            }
        }
        Some("message_stop") => {
            // The message ended before these blocks were closed: deliver the
            // flushed text of every block, then close that block, before the
            // message terminal. Reasoning never reaches this list, so it is
            // never emitted as text.
            if let Some(blocks) = flushed_blocks.as_ref().and_then(|blocks| blocks.as_array()) {
                for block in blocks {
                    let index = block
                        .get("index")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    let text = block
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    if !text.is_empty() {
                        events.push(flushed_text_delta_event(index, text));
                    }
                    events.push(flushed_block_stop_event(index));
                }
            }
        }
        _ => {}
    }
    (events, clean_frame)
}

#[cfg(test)]
mod tests {
    use super::split_flushed_anthropic_frame;

    #[test]
    fn flushed_text_at_a_block_stop_emits_a_delta_and_cleans_the_frame() {
        let stop = serde_json::json!({
            "type": "content_block_stop",
            "index": 2,
            "_ccr_flushed_text": "<thi"
        })
        .to_string();

        let (events, clean) = split_flushed_anthropic_frame(&stop);
        assert_eq!(events.len(), 1, "one delta must be emitted");
        assert_eq!(
            events[0],
            "event: content_block_delta\ndata: {\"delta\":{\"text\":\"<thi\",\"type\":\"text_delta\"},\"index\":2,\"type\":\"content_block_delta\"}\n\n"
        );
        let clean_val: serde_json::Value = serde_json::from_str(&clean).unwrap();
        assert_eq!(
            clean_val,
            serde_json::json!({"type": "content_block_stop", "index": 2})
        );
    }

    #[test]
    fn a_raw_stop_frame_with_a_text_extension_is_forwarded_unchanged() {
        // An upstream frame that carries a `text` extension must not become
        // visible assistant text when no transformer produced it.
        let stop = serde_json::json!({
            "type": "content_block_stop",
            "index": 0,
            "text": "upstream extension"
        })
        .to_string();

        let (events, clean) = split_flushed_anthropic_frame(&stop);
        assert!(events.is_empty(), "a raw frame emitted a synthetic delta");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&clean).unwrap(),
            serde_json::json!({
                "type": "content_block_stop",
                "index": 0,
                "text": "upstream extension"
            }),
            "the raw payload was not preserved"
        );
    }

    #[test]
    fn flushed_blocks_at_a_message_stop_close_every_block() {
        let stop = serde_json::json!({
            "type": "message_stop",
            "_ccr_flushed_blocks": [
                {"index": 0, "text": "<thi"},
                {"index": 1, "text": "<th"}
            ]
        })
        .to_string();

        let (events, clean) = split_flushed_anthropic_frame(&stop);
        assert_eq!(events.len(), 4, "a delta and a stop per block: {events:?}");
        assert!(events[0].contains("\"index\":0") && events[0].contains("<thi"));
        assert!(
            events[1].starts_with("event: content_block_stop") && events[1].contains("\"index\":0")
        );
        assert!(events[2].contains("\"index\":1") && events[2].contains("<th"));
        assert!(
            events[3].starts_with("event: content_block_stop") && events[3].contains("\"index\":1")
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&clean).unwrap(),
            serde_json::json!({"type": "message_stop"}),
            "the message_stop must not carry the flush list"
        );
    }

    #[test]
    fn a_message_stop_never_emits_a_delta_for_an_empty_flush() {
        let stop = serde_json::json!({
            "type": "message_stop",
            "_ccr_flushed_blocks": []
        })
        .to_string();

        let (events, clean) = split_flushed_anthropic_frame(&stop);
        assert!(events.is_empty());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&clean).unwrap(),
            serde_json::json!({"type": "message_stop"})
        );
    }
}
