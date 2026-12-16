// SPDX-License-Identifier: AGPL-3.0-or-later
//! Anthropic SSE streaming with token tracking.
//!
//! `events.rs` owns pseudo-streaming event emission and transformer flush
//! event synthesis; this module owns the live stream pump.

mod events;

pub(super) use events::{emit_anthropic_sse_events, flushed_events_from_flush};

use super::pump::{
    pump_sse_stream, send_sse_payload, send_stream_timeout_error, BoxByteStream, SsePump,
};
use crate::metrics::{
    record_cost, record_stream_terminal, record_throughput, record_ttft, record_usage,
    verify_token_usage, ActiveStreamGuard,
};
use crate::sse::{SseFrame, StreamVerifyCtx};
use crate::transformer::TransformerChain;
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
