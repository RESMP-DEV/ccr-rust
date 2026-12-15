// SPDX-License-Identifier: AGPL-3.0-or-later
use super::super::translate_response::{
    close_open_content_blocks, create_stream_stop_events, invalid_tool_arguments,
    translate_stream_chunk_to_anthropic, StreamTranslationState,
};
use super::super::types::*;
use super::anthropic::flushed_events_from_flush;
use super::{
    pump_sse_stream, send_sse_payload, send_sse_payload_passthrough, send_stream_timeout_error,
    BoxByteStream, SsePump,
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
use tracing::debug;
// ============================================================================
// Streaming Response Translation
// ============================================================================
/// Close open blocks, report truncated tool arguments, and return whether
/// any invalid arguments prevent a normal terminal and route success.
async fn close_translated_blocks(
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    state: &mut StreamTranslationState,
) -> bool {
    for event in close_open_content_blocks(state) {
        let event_json = serde_json::to_string(&event).unwrap_or_default();
        let sse_data = format!("event: {}\ndata: {}\n\n", event.event_type, event_json);
        let _ = tx.send(Ok(Bytes::from(sse_data))).await;
    }
    let invalid_arguments = invalid_tool_arguments(state);
    for (index, arguments) in &invalid_arguments {
        let payload = serde_json::json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": format!(
                    "CCR stream ended with truncated tool arguments for content block {index} (accumulated {} bytes of invalid JSON)",
                    arguments.len()
                )
            }
        });
        let sse_data = format!("event: error\ndata: {}\n\n", payload);
        let _ = tx.send(Ok(Bytes::from(sse_data))).await;
    }
    !invalid_arguments.is_empty()
}

/// Outcome of flushing buffered visible text from the transformer chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlushOutcome {
    Nothing,
    Sent,
    SendFailed,
}

/// Flush the text a stateful transformer held back for a possible tag.
///
/// Called when the provider sends `[DONE]` without a `finish_reason` chunk or
/// closes cleanly at EOF. A synthetic terminal chunk for the stream makes the
/// chain release the text it held back, and that text is translated through
/// `StreamTranslationState` before the open blocks are closed. The stop reason
/// of the stream is left unchanged, and text held inside a thinking block stays
/// dropped.
#[allow(clippy::too_many_arguments)]
async fn flush_translated_pending_text(
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    chain: &TransformerChain,
    pump: &mut SsePump,
    translation_state: &mut StreamTranslationState,
    stream_id: &str,
    seen_choices: &[u64],
) -> FlushOutcome {
    let indices: Vec<u64> = if seen_choices.is_empty() {
        vec![0]
    } else {
        seen_choices.to_vec()
    };
    let synthetic_choices: Vec<serde_json::Value> = indices
        .iter()
        .map(|&index| serde_json::json!({"index": index, "delta": {}, "finish_reason": "stop"}))
        .collect();
    let synthetic = serde_json::json!({
        "id": stream_id,
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "",
        "choices": synthetic_choices
    })
    .to_string();
    let (transformed, rollback) = chain.apply_frame_str_tracked(&synthetic);
    let mut rollback = Some(rollback);
    let parsed = serde_json::from_str::<OpenAIStreamChunk>(&transformed).ok();
    let flushed: String = parsed
        .as_ref()
        .map(|chunk| {
            chunk
                .choices
                .iter()
                .filter_map(|choice| choice.delta.content.as_deref())
                .collect()
        })
        .unwrap_or_default();
    if flushed.is_empty() {
        // The synthetic frame is never forwarded when no delta text was
        // produced, so always roll back any state mutations from the probe.
        if let Some(handle) = rollback.take() {
            handle.rollback();
        }
        return FlushOutcome::Nothing;
    }
    let flush_chunk = OpenAIStreamChunk {
        id: stream_id.to_string(),
        object: "chat.completion.chunk".to_string(),
        created: 0,
        model: String::new(),
        choices: vec![OpenAIStreamChoice {
            index: *indices.last().unwrap_or(&0) as u32,
            delta: OpenAIDelta {
                role: None,
                content: Some(flushed),
                reasoning_content: None,
                tool_calls: None,
            },
            // Leave translation_state.finish_reason untouched.
            finish_reason: None,
        }],
        usage: None,
    };
    let events = translate_stream_chunk_to_anthropic(&flush_chunk, translation_state);
    for event in events {
        let event_json = serde_json::to_string(&event).unwrap_or_default();
        let sse_data = format!("event: {}\ndata: {}\n\n", event.event_type, event_json);
        if !send_sse_payload(tx, Bytes::from(sse_data), pump).await {
            if let Some(handle) = rollback.take() {
                handle.rollback();
            }
            return FlushOutcome::SendFailed;
        }
    }
    drop(rollback);
    FlushOutcome::Sent
}

/// Emit the terminal Anthropic events for a translated OpenAI stream.
///
/// Every content block that is still open is closed exactly once, truncated
/// tool arguments are reported before the terminal `message_stop`, and the
/// message ends with `message_delta` plus `message_stop`. A stream that never
/// saw a finish reason reports `stop_reason: null`, so a conforming client can
/// tell the message did not complete normally. Returns whether invalid tool
/// arguments were reported.
async fn send_translated_terminal_events(
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    state: &mut StreamTranslationState,
    usage: AnthropicUsage,
) -> bool {
    let has_invalid_arguments = close_translated_blocks(tx, state).await;
    // Tool arguments that never formed valid JSON mean the message did not
    // complete normally, so the terminal never reports a mapped stop reason.
    let finish_reason = state.effective_finish_reason(has_invalid_arguments);
    for event in create_stream_stop_events(Some(usage), finish_reason) {
        let event_json = serde_json::to_string(&event).unwrap_or_default();
        let sse_data = format!("event: {}\ndata: {}\n\n", event.event_type, event_json);
        let _ = tx.send(Ok(Bytes::from(sse_data))).await;
    }
    has_invalid_arguments
}
/// Stream response with OpenAI -> Anthropic translation.
pub async fn stream_response_translated(
    byte_stream: BoxByteStream,
    buffer_size: usize,
    mut verify_ctx: Option<StreamVerifyCtx>,
    model_name: &str,
    chain: TransformerChain,
) -> Response {
    let _model_name = model_name.to_string();
    let chain = chain.fresh_for_stream();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(buffer_size);
    let active_stream_guard = ActiveStreamGuard::from_current_scope();
    let completion = crate::sse::take_stream_completion(
        verify_ctx
            .as_mut()
            .and_then(|ctx| ctx.circuit_attempt.take()),
    );
    tokio::spawn(async move {
        let _active_stream_guard = active_stream_guard;
        let mut stream = byte_stream;
        let mut translation_state = StreamTranslationState::new();
        let mut accumulated_content = String::new();
        let mut accumulated_reasoning = String::new();
        let mut input_tokens: u64 = 0;
        let mut output_tokens: u64 = 0;
        let mut cache_read_input_tokens: Option<u64> = None;
        let mut reasoning_tokens: Option<u64> = None;
        let stream_start = verify_ctx.as_ref().map(|ctx| ctx.stream_start);
        let tier_name = verify_ctx
            .as_ref()
            .map(|ctx| ctx.tier_name.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let frontend = verify_ctx
            .as_ref()
            .map(|ctx| ctx.frontend)
            .unwrap_or(crate::frontend::FrontendType::Codex);
        let idle_timeout = verify_ctx
            .as_ref()
            .map(|ctx| ctx.stream_idle_timeout)
            .unwrap_or_else(|| std::time::Duration::from_secs(120));
        let mut first_token_time: Option<std::time::Instant> = None;
        let mut last_token_time: Option<std::time::Instant> = None;
        let mut saw_openai_terminal = false;
        let mut transport_error = false;
        // Id and choice indices of the upstream chunks, so a synthetic terminal
        // frame addresses every parse position touched during the stream.
        let mut last_stream_id: Option<String> = None;
        let mut seen_choices: Vec<u64> = Vec::new();
        let mut flushed_pending = false;
        let mut pump = SsePump::new(idle_timeout, completion);

        pump_sse_stream! {
            pump: pump,
            stream: stream,
            tx: tx,
            tier_name: tier_name,
            frame: frame,
            forwarded: forwarded,
            disconnect_log: "Client disconnected, aborting upstream",
            on_transport_error: {
                // Close the blocks the tail opened before the
                // body error, so the client does not keep a tool
                // block open across a failed stream. The message
                // terminal stays unsent: this stream did not
                // complete.
                close_translated_blocks(&tx, &mut translation_state).await;
            },
            after_transport_error: {
                transport_error = true;
            },
            handle_frame: {
                let original = frame.data.trim();
                if original == "[DONE]" {
                    saw_openai_terminal = true;
                    // A provider that ends with `[DONE]` and no
                    // `finish_reason` chunk leaves the text the chain held
                    // back for a possible tag undelivered.
                    if !flushed_pending {
                        flushed_pending = true;
                        match flush_translated_pending_text(
                            &tx,
                            &chain,
                            &mut pump,
                            &mut translation_state,
                            last_stream_id.as_deref().unwrap_or_default(),
                            &seen_choices,
                        )
                        .await
                        {
                            FlushOutcome::Sent => forwarded = true,
                            FlushOutcome::Nothing => {}
                            FlushOutcome::SendFailed => break,
                        }
                    }
                    continue;
                }
                if original.is_empty() {
                    continue;
                }
                // Transformers run before any frame reaches the client.
                // The rollback handle keeps the mutated transformer state
                // uncommitted until the frame is delivered.
                let event_hint = frame.event.as_deref();
                let (mut transformed, mut flush, rollback) = chain
                    .apply_frame_str_tracked_with_validator(
                        original,
                        event_hint,
                        serde_json::Value::is_object,
                    );
                // Dropping the handle commits the mutated state, so every early
                // exit before delivery (fallback, send failure, or client
                // disconnect) must roll back explicitly.
                let mut rollback = Some(rollback);

                // Try to parse as OpenAI stream chunk
                let parsed = match serde_json::from_str::<OpenAIStreamChunk>(&transformed) {
                    Ok(chunk) => Some(chunk),
                    Err(_) if transformed == original => None,
                    // A transformer produced something that is no longer a
                    // valid chunk: roll the mutated transformer state back
                    // and fall back to the untransformed frame, so a frame
                    // the client never sees cannot advance the parse
                    // position of a stateful transformer.
                    Err(_) => match serde_json::from_str::<OpenAIStreamChunk>(original) {
                        Ok(chunk) => {
                            if let Some(handle) = rollback.take() {
                                handle.rollback();
                            }
                            transformed = original.to_string();
                            flush = crate::transformer::FrameFlush::default();
                            debug!(
                                "transformed streaming frame is not an OpenAI chunk; \
                                 forwarding original frame"
                            );
                            Some(chunk)
                        }
                        Err(_) => None,
                    },
                };
                let json_str = transformed.as_str();
                if let Some(chunk) = parsed {
                    last_stream_id = Some(chunk.id.clone());
                    if let Some(choice) = chunk.choices.first() {
                        let idx = choice.index as u64;
                        if !seen_choices.contains(&idx) {
                            seen_choices.push(idx);
                        }
                    }
                    // Accumulate usage info
                    if let Some(ref usage) = chunk.usage {
                        input_tokens = usage.prompt_tokens;
                        output_tokens = usage.completion_tokens;
                        cache_read_input_tokens = usage
                            .prompt_tokens_details
                            .as_ref()
                            .and_then(|details| details.get("cached_tokens"))
                            .and_then(|value| value.as_u64())
                            .or(cache_read_input_tokens);
                        reasoning_tokens = usage
                            .completion_tokens_details
                            .as_ref()
                            .and_then(|details| details.get("reasoning_tokens"))
                            .and_then(|value| value.as_u64())
                            .or(reasoning_tokens);
                    }
                    let was_first = translation_state.is_first;
                    let events =
                        translate_stream_chunk_to_anthropic(&chunk, &mut translation_state);
                    saw_openai_terminal |= translation_state.finish_reason.is_some();
                    if was_first {
                        first_token_time = Some(std::time::Instant::now());
                    }
                    last_token_time = Some(std::time::Instant::now());
                    for event in events {
                        // The chain already ran on the OpenAI chunk above,
                        // so the translated Anthropic event is forwarded
                        // as it is: a second transform pass would apply the
                        // transformers twice to the same content.
                        let event_json = serde_json::to_string(&event).unwrap_or_default();
                        let sse_data = format!(
                            "event: {}\ndata: {}\n\n",
                            event.event_type, event_json
                        );
                        if !send_sse_payload(&tx, Bytes::from(sse_data), &mut pump).await {
                            if let Some(handle) = rollback.take() {
                                handle.rollback();
                            }
                            break;
                        }
                        forwarded = true;
                    }

                    // The estimate of the upstream output counts the text
                    // the provider produced, not the text the client sees:
                    // a transformer that strips reasoning must not zero it.
                    let original_chunk = serde_json::from_str::<OpenAIStreamChunk>(original).ok();
                    let accounted = original_chunk.as_ref().unwrap_or(&chunk);
                    if let Some(choice) = accounted.choices.first() {
                        if let Some(ref content) = choice.delta.content {
                            accumulated_content.push_str(content);
                        }
                        if let Some(ref reasoning) = choice.delta.reasoning_content {
                            accumulated_reasoning.push_str(reasoning);
                        }
                    }
                } else {
                    // Pass through frames that don't parse as OpenAI chunks,
                    // keeping the transformed JSON when a transformer
                    // produced one. Any out-of-band flushed text from an
                    // accepted transformer chain is emitted as Anthropic events
                    // before the frame itself.
                    let sse_data = if json_str != original
                        && serde_json::from_str::<serde_json::Value>(json_str).is_ok()
                    {
                        SseFrame {
                            event: frame.event.clone(),
                            data: json_str.to_string(),
                        }
                        .to_sse_string()
                    } else {
                        frame.to_sse_string()
                    };
                    let flushed_events = flushed_events_from_flush(json_str, event_hint, &flush);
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
                    if !send_sse_payload_passthrough(&tx, Bytes::from(sse_data), &mut pump).await {
                        if let Some(handle) = rollback.take() {
                            handle.rollback();
                        }
                        break;
                    }
                    drop(rollback);
                    forwarded = true;
                }
            },
        }

        if pump.ended_with_timeout {
            if let Some(c) = pump.completion.take() {
                c.finish_timeout();
            }
            // Record the timeout before sending on `tx`, which can block if
            // the client stopped reading with a full buffer.
            record_stream_terminal(&tier_name, frontend, pump.terminal_outcome);
            send_stream_timeout_error(&tx, &tier_name, idle_timeout).await;
            // An idle timeout is not a clean completion: close the open
            // content blocks and report truncated tool arguments, but do not
            // emit a success-shaped `message_delta`/`message_stop` terminal,
            // and do not record usage or route success for a stream that
            // never finished.
            close_translated_blocks(&tx, &mut translation_state).await;
            return;
        }

        pump.upstream_completed_cleanly &= saw_openai_terminal;
        if pump.upstream_completed_cleanly {
            pump.terminal_outcome = "clean_end";
        }

        // Send final stop events (estimate output from content if no usage reported)
        let resolved_output_tokens = if input_tokens > 0 || output_tokens > 0 {
            output_tokens
        } else {
            ((accumulated_content.len() + accumulated_reasoning.len()) / 4) as u64
        };
        let mut usage = Some(AnthropicUsage {
            input_tokens,
            output_tokens: resolved_output_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens: None,
            reasoning_tokens,
        });

        // OpenAI-compatible streams may omit the final usage chunk, leaving
        // input_tokens == 0 (translated Anthropic→OpenAI requests do not set
        // stream_options.include_usage). Fall back to the pre-request estimate
        // BEFORE serializing the stop events so the client-visible SSE usage
        // matches what /v1/usage and cost accounting record, mirroring
        // stream_anthropic_response_with_tracking. Drift verification below
        // deliberately keeps the raw upstream value.
        if let (Some(ctx), Some(usage)) = (&verify_ctx, usage.as_mut()) {
            if usage.input_tokens == 0 && ctx.local_estimate > 0 {
                usage.input_tokens = ctx.local_estimate;
            }
        }

        let mut has_invalid_arguments = false;
        if !transport_error {
            if !flushed_pending && !saw_openai_terminal && !tx.is_closed() {
                let _ = flush_translated_pending_text(
                    &tx,
                    &chain,
                    &mut pump,
                    &mut translation_state,
                    last_stream_id.as_deref().unwrap_or_default(),
                    &seen_choices,
                )
                .await;
            }
            has_invalid_arguments = send_translated_terminal_events(
                &tx,
                &mut translation_state,
                usage.clone().unwrap_or_default(),
            )
            .await;
        }

        // Record usage and verify token drift if we have context
        if let Some(ref mut ctx) = verify_ctx {
            if let Some(ref usage) = usage {
                // usage.input_tokens was normalized against the pre-request
                // estimate above. Drift verification receives the raw
                // upstream value instead: when the provider omitted usage
                // (raw 0) there is nothing to compare, and passing the
                // substituted estimate would record a false 0% drift sample.
                let cache_read = usage.cache_read_input_tokens.unwrap_or(0);
                record_usage(
                    &ctx.tier_name,
                    usage.input_tokens,
                    usage.output_tokens,
                    cache_read,
                    0,
                    Some(ctx.served_model.as_str()),
                    usage.reasoning_tokens.unwrap_or(0),
                );
                verify_token_usage(&ctx.tier_name, ctx.local_estimate, input_tokens);
                if let Some(cost) = ctx.pricing.and_then(|p| {
                    // OpenAI-style prompt_tokens already include the cached
                    // share; bill that share at the cached rate when one is
                    // configured (zero otherwise, keeping a lower bound).
                    p.estimate_request_cost_usd_with_cache(
                        usage.input_tokens.saturating_sub(cache_read),
                        cache_read,
                        0,
                        usage.output_tokens,
                    )
                }) {
                    record_cost(&ctx.tier_name, cost);
                }
            }

            // Record TTFT and throughput metrics
            let final_output = usage.as_ref().map(|u| u.output_tokens).unwrap_or(0);
            let ttft_secs = first_token_time
                .map(|ft| ft.duration_since(stream_start.unwrap_or(ft)).as_secs_f64())
                .unwrap_or(0.0);
            if ttft_secs > 0.0 {
                record_ttft(&ctx.tier_name, ttft_secs);
            }
            if let (Some(ft), Some(lt)) = (first_token_time, last_token_time) {
                let gen_secs = lt.duration_since(ft).as_secs_f64();
                if gen_secs > 0.0 && final_output > 0 {
                    record_throughput(&ctx.tier_name, final_output, gen_secs, ttft_secs);
                }
            }

            if pump.upstream_completed_cleanly && !has_invalid_arguments {
                if let Some(permit) = ctx.admission_permit.as_ref() {
                    permit.record_success();
                }
                if let Some(ref tracker) = ctx.ratelimit_tracker {
                    let (remaining, reset_at) = ctx.rate_limit_info.unwrap_or((None, None));
                    tracker.record_success_if_current(
                        &ctx.ratelimit_key,
                        ctx.ratelimit_generation,
                        remaining,
                        reset_at,
                    );
                }
            }
        }
        if let Some(c) = pump.completion.take() {
            c.finish_outcome(pump.upstream_completed_cleanly, has_invalid_arguments);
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
