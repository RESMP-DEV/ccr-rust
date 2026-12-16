// SPDX-License-Identifier: AGPL-3.0-or-later
//! Block-close, pending-text flush, and terminal-event helpers for the
//! translated OpenAI streaming path.

use super::super::pump::{send_sse_payload, SsePump};
use crate::router::translate_response::{
    close_open_content_blocks, create_stream_stop_events, invalid_tool_arguments,
    translate_stream_chunk_to_anthropic, StreamTranslationState,
};
use crate::router::types::*;
use crate::transformer::TransformerChain;
use bytes::Bytes;

/// Close open blocks, report truncated tool arguments, and return whether
/// any invalid arguments prevent a normal terminal and route success.
pub(in crate::router::streaming) async fn close_translated_blocks(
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
pub(in crate::router::streaming) enum FlushOutcome {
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
pub(in crate::router::streaming) async fn flush_translated_pending_text(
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
pub(in crate::router::streaming) async fn send_translated_terminal_events(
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
