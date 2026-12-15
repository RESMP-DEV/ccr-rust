// SPDX-License-Identifier: AGPL-3.0-or-later
// OpenAI Chat Completions compatibility layer.
//
// Converts between Anthropic format and OpenAI chat completions format.
// This handles the `/v1/chat/completions` endpoint.

use axum::{
    body::{to_bytes, Body},
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use futures::StreamExt;
use std::collections::{HashMap, VecDeque};
use tokio_stream::wrappers::ReceiverStream;
use tracing::error;

use crate::frontend::codex::CodexFrontend;
use crate::frontend::detect_frontend;
use crate::frontend::Frontend;
use crate::sse::SseFrameDecoder;
use crate::transform::anthropic_to_openai::AnthropicToOpenAiResponseTransformer;
use crate::transformer::Transformer;

use super::{
    handle_messages_with_context, AnthropicContentBlock, AnthropicRequest, AnthropicResponse,
    AppState, InboundPassthrough, Message,
};

/// Rewrite OpenAI-style `image_url` content blocks into Anthropic `image`
/// blocks in place.
///
/// Everything downstream of `internal_request_to_anthropic_request` is
/// Anthropic-shaped: Anthropic-protocol providers send message content
/// directly, and the Anthropic→OpenAI translators only understand
/// Anthropic-style `image` blocks. Frontends such as Codex keep OpenAI
/// blocks raw inside that content, so without this rewrite first-turn
/// images are silently ignored by Anthropic endpoints, and the
/// tool-normalization round-trip stringifies them into text.
fn anthropicize_openai_image_blocks(content: &mut serde_json::Value) {
    let Some(blocks) = content.as_array_mut() else {
        return;
    };
    for block in blocks.iter_mut() {
        if let Some(converted) = super::translate_request::openai_image_block_to_anthropic(block) {
            *block = converted;
        }
    }
}

fn strip_responses_passthrough_keys(value: &mut serde_json::Value) {
    if let Some(object) = value.as_object_mut() {
        object.remove(super::RESPONSES_REQUEST_PASSTHROUGH_KEY);
        object.remove(super::RESPONSES_RESPONSE_PASSTHROUGH_KEY);
    }
}

pub(super) fn build_inbound_passthrough(
    request_body: &serde_json::Value,
    native_responses_request: Option<serde_json::Value>,
) -> InboundPassthrough {
    let mut openai_chat = request_body.clone();
    strip_responses_passthrough_keys(&mut openai_chat);
    let native_responses = native_responses_request.map(|mut req| {
        strip_responses_passthrough_keys(&mut req);
        req
    });
    InboundPassthrough {
        openai_chat: Some(openai_chat),
        native_responses,
    }
}

fn openai_tool_choice_to_anthropic(choice: &serde_json::Value) -> Option<serde_json::Value> {
    match choice {
        serde_json::Value::String(s) => match s.as_str() {
            "auto" => Some(serde_json::json!({"type": "auto"})),
            "required" => Some(serde_json::json!({"type": "any"})),
            "none" => Some(serde_json::json!({"type": "none"})),
            _ => None,
        },
        serde_json::Value::Object(map) => match map.get("type").and_then(serde_json::Value::as_str)
        {
            Some("auto") => Some(serde_json::json!({"type": "auto"})),
            Some("any") => Some(serde_json::json!({"type": "any"})),
            Some("none") => Some(serde_json::json!({"type": "none"})),
            Some("tool") => map
                .get("name")
                .and_then(serde_json::Value::as_str)
                .filter(|name| !name.is_empty())
                .map(|name| serde_json::json!({"type": "tool", "name": name})),
            Some("function") => map
                .get("function")
                .and_then(serde_json::Value::as_object)
                .and_then(|func| func.get("name"))
                .and_then(serde_json::Value::as_str)
                .or_else(|| map.get("name").and_then(serde_json::Value::as_str))
                .filter(|name| !name.is_empty())
                .map(|name| serde_json::json!({"type": "tool", "name": name})),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn internal_request_to_anthropic_request(
    req: crate::frontend::InternalRequest,
) -> AnthropicRequest {
    let (thinking, output_config) =
        super::reasoning_controls::from_extra_params(req.extra_params.as_ref());
    let mut extra = serde_json::Map::new();
    let disable_parallel_tool_use = req
        .extra_params
        .as_ref()
        .and_then(|params| params.get("parallel_tool_calls"))
        .and_then(serde_json::Value::as_bool)
        == Some(false);
    let mut tool_choice = req
        .tool_choice
        .as_ref()
        .and_then(openai_tool_choice_to_anthropic);
    if disable_parallel_tool_use {
        if let Some(ref mut choice) = tool_choice {
            if choice.get("type").and_then(serde_json::Value::as_str) != Some("none") {
                if let Some(obj) = choice.as_object_mut() {
                    obj.insert(
                        "disable_parallel_tool_use".to_string(),
                        serde_json::Value::Bool(true),
                    );
                }
            }
        } else if req.tools.as_ref().is_some_and(|tools| !tools.is_empty()) {
            tool_choice = Some(serde_json::json!({
                "type": "auto",
                "disable_parallel_tool_use": true
            }));
        }
    }
    if let Some(tool_choice) = tool_choice {
        extra.insert("tool_choice".to_string(), tool_choice);
    }
    if let Some(stop_sequences) = req.stop_sequences.filter(|seqs| !seqs.is_empty()) {
        extra.insert(
            "stop_sequences".to_string(),
            serde_json::Value::Array(
                stop_sequences
                    .into_iter()
                    .map(serde_json::Value::String)
                    .collect(),
            ),
        );
    }
    if let Some(top_p) = req
        .extra_params
        .as_ref()
        .and_then(|params| params.get("top_p"))
        .filter(|value| value.as_f64().is_some_and(f64::is_finite))
    {
        extra.insert("top_p".to_string(), top_p.clone());
    }

    AnthropicRequest {
        model: req.model,
        messages: req
            .messages
            .into_iter()
            .map(|mut m| {
                anthropicize_openai_image_blocks(&mut m.content);
                Message {
                    role: m.role,
                    content: m.content,
                    tool_call_id: m.tool_call_id,
                }
            })
            .collect(),
        system: req.system,
        max_tokens: req.max_tokens,
        temperature: req.temperature,
        stream: req.stream,
        tools: req.tools.map(|tools| {
            tools
                .into_iter()
                .map(|t| {
                    serde_json::json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.input_schema.unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}}))
                    })
                })
                .collect()
        }),
        extra,
        thinking,
        output_config,
    }
}

pub(super) fn anthropic_response_to_internal(
    response: AnthropicResponse,
) -> crate::frontend::InternalResponse {
    // Redacted thinking has no readable text for the OpenAI surface; dropping
    // it matches the streaming path, which never surfaces it either.
    let content = response
        .content
        .into_iter()
        .filter_map(|block| match block {
            AnthropicContentBlock::Text { text } => {
                Some(crate::frontend::ContentBlock::Text { text })
            }
            AnthropicContentBlock::Thinking {
                thinking,
                signature,
            } => Some(crate::frontend::ContentBlock::Thinking {
                thinking,
                signature: if signature.is_empty() {
                    None
                } else {
                    Some(signature)
                },
            }),
            AnthropicContentBlock::RedactedThinking { .. } => None,
            AnthropicContentBlock::ToolUse { id, name, input } => {
                Some(crate::frontend::ContentBlock::ToolUse { id, name, input })
            }
        })
        .collect();

    let mut extra_data = serde_json::Map::new();
    if let Some(reasoning_content) = response.reasoning_content {
        extra_data.insert(
            "reasoning_content".to_string(),
            serde_json::Value::String(reasoning_content),
        );
    }
    if let Some(refusal) = response.refusal {
        extra_data.insert("refusal".to_string(), serde_json::Value::String(refusal));
    }
    if let Some(response_status) = response.response_status {
        extra_data.insert(
            "response_status".to_string(),
            serde_json::Value::String(response_status),
        );
    }
    if let Some(incomplete_details) = response.incomplete_details {
        extra_data.insert("incomplete_details".to_string(), incomplete_details);
    }
    crate::frontend::InternalResponse {
        id: response.id,
        response_type: response.response_type,
        role: response.role,
        model: response.model,
        content,
        stop_reason: response.stop_reason,
        usage: Some(crate::frontend::Usage {
            input_tokens: response.usage.input_tokens,
            output_tokens: response.usage.output_tokens,
            input_tokens_details: response
                .usage
                .cache_read_input_tokens
                .map(|cached_tokens| serde_json::json!({"cached_tokens": cached_tokens})),
            output_tokens_details: response
                .usage
                .reasoning_tokens
                .map(|reasoning_tokens| serde_json::json!({"reasoning_tokens": reasoning_tokens})),
        }),
        extra_data: (!extra_data.is_empty()).then_some(serde_json::Value::Object(extra_data)),
    }
}

async fn convert_anthropic_json_response_to_openai(response: Response) -> Response {
    let (mut parts, body) = response.into_parts();
    let body_bytes = match to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(err) => {
            error!("Failed to read Anthropic response body: {}", err);
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({"error": "Failed to read upstream response"})),
            )
                .into_response();
        }
    };

    if parts.status != StatusCode::OK {
        // Normalize rate limit errors
        if parts.status == StatusCode::TOO_MANY_REQUESTS {
            if let Ok(mut error_json) = serde_json::from_slice::<serde_json::Value>(&body_bytes) {
                if let Some(error_obj) = error_json.get_mut("error").and_then(|e| e.as_object_mut())
                {
                    error_obj.insert(
                        "type".to_string(),
                        serde_json::Value::String("rate_limit_error".to_string()),
                    );
                    error_obj.insert(
                        "code".to_string(),
                        serde_json::Value::String("rate_limited".to_string()),
                    );

                    if let Some(retry_after) = parts
                        .headers
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<i64>().ok())
                    {
                        error_obj.insert("retry_after".to_string(), serde_json::json!(retry_after));
                    }
                }

                return Response::from_parts(
                    parts,
                    Body::from(serde_json::to_vec(&error_json).unwrap_or(body_bytes.to_vec())),
                );
            }
        }
        return Response::from_parts(parts, Body::from(body_bytes));
    }

    let anthropic_response: AnthropicResponse = match serde_json::from_slice(&body_bytes) {
        Ok(resp) => resp,
        Err(_) => {
            // If the payload is not Anthropic-shaped, pass through unchanged.
            return Response::from_parts(parts, Body::from(body_bytes));
        }
    };

    let internal_response = anthropic_response_to_internal(anthropic_response);
    let frontend = CodexFrontend::new();
    let serialized = match frontend.serialize_response(internal_response) {
        Ok(bytes) => bytes,
        Err(err) => {
            error!("Failed to serialize OpenAI response: {}", err);
            return Response::from_parts(parts, Body::from(body_bytes));
        }
    };

    parts.headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    Response::from_parts(parts, Body::from(serialized))
}

fn remap_anthropic_tool_call_index(
    event: &mut serde_json::Value,
    tool_indices: &mut HashMap<u64, u64>,
    next_tool_index: &mut u64,
) {
    let event_type = event.get("type").and_then(serde_json::Value::as_str);
    let block_index = event.get("index").and_then(serde_json::Value::as_u64);
    let Some(block_index) = block_index else {
        return;
    };

    let is_tool_start = event_type == Some("content_block_start")
        && event
            .get("content_block")
            .and_then(|block| block.get("type"))
            .and_then(serde_json::Value::as_str)
            == Some("tool_use");
    if is_tool_start {
        let dense_index = *tool_indices.entry(block_index).or_insert_with(|| {
            let index = *next_tool_index;
            *next_tool_index += 1;
            index
        });
        event["index"] = serde_json::json!(dense_index);
        return;
    }

    let is_tool_delta = event_type == Some("content_block_delta")
        && event
            .get("delta")
            .and_then(|delta| delta.get("partial_json"))
            .is_some();
    if is_tool_delta {
        if let Some(dense_index) = tool_indices.get(&block_index) {
            event["index"] = serde_json::json!(dense_index);
        }
    }
}

async fn convert_anthropic_stream_response_to_openai(response: Response) -> Response {
    let (mut parts, body) = response.into_parts();
    let request_guard = super::types::take_request_guard(&mut parts);

    if parts.status != StatusCode::OK {
        // For error responses, read the whole body (it's likely small)
        let body_bytes = match to_bytes(body, usize::MAX).await {
            Ok(bytes) => bytes,
            Err(_) => return Response::from_parts(parts, Body::empty()),
        };

        // Normalize rate limit errors
        if parts.status == StatusCode::TOO_MANY_REQUESTS {
            if let Ok(mut error_json) = serde_json::from_slice::<serde_json::Value>(&body_bytes) {
                if let Some(error_obj) = error_json.get_mut("error").and_then(|e| e.as_object_mut())
                {
                    error_obj.insert(
                        "type".to_string(),
                        serde_json::Value::String("rate_limit_error".to_string()),
                    );
                    error_obj.insert(
                        "code".to_string(),
                        serde_json::Value::String("rate_limited".to_string()),
                    );

                    if let Some(retry_after) = parts
                        .headers
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<i64>().ok())
                    {
                        error_obj.insert("retry_after".to_string(), serde_json::json!(retry_after));
                    }
                }

                return Response::from_parts(
                    parts,
                    Body::from(serde_json::to_vec(&error_json).unwrap_or(body_bytes.to_vec())),
                );
            }
        }

        return Response::from_parts(parts, Body::from(body_bytes));
    }

    parts.headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/event-stream"),
    );

    // Create a channel for streaming response
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(100);

    tokio::spawn(async move {
        // The upstream stream task (`stream_anthropic_response_with_tracking` or
        // `stream_response_translated`) owns the single `ActiveStreamGuard` so
        // translated `/v1/chat/completions` and `/v1/responses` streams are not
        // double-counted.
        let mut stream = body.into_data_stream();
        let mut decoder = SseFrameDecoder::new();
        let transformer = AnthropicToOpenAiResponseTransformer;
        // The upstream terminal marker and the OpenAI terminal are separate
        // facts. A terminal upstream frame can still be followed by frames
        // that carry the closing fragment of a tool argument, so the terminal
        // is recorded here and `data: [DONE]` is emitted once, at stream end.
        let mut message_stop_seen = false;
        let mut prompt_tokens = None;
        let mut completion_tokens = None;
        let mut cached_tokens = None;
        let mut reasoning_tokens = None;
        let mut tool_indices = HashMap::new();
        let mut next_tool_index = 0;
        let mut response_id = None;
        let mut response_model = None;
        let mut pending_frames = VecDeque::new();
        let mut upstream_ended = false;
        let mut transport_error = false;

        loop {
            if pending_frames.is_empty() {
                if upstream_ended {
                    break;
                }

                tokio::select! {
                    chunk = stream.next() => {
                        let Some(chunk_res) = chunk else {
                            // Recover a final frame that ended without its
                            // blank-line terminator before the body ends.
                            pending_frames.extend(decoder.finish());
                            upstream_ended = true;
                            continue;
                        };
                        match chunk_res {
                            Ok(bytes) => pending_frames.extend(decoder.push(&bytes)),
                            Err(e) => {
                                error!("Stream read error: {}", e);
                                // A transport error can follow a complete,
                                // newline-terminated frame whose blank-line
                                // separator never arrived. Flush it before the
                                // stream ends so the tail is not lost, then
                                // emit a structured SSE error frame and a
                                // clean terminal instead of tearing down the
                                // chunked body.
                                pending_frames.extend(decoder.finish());
                                // The full error is logged above; it is never
                                // echoed to the client because the display
                                // text of an `std::io::Error` can carry
                                // internal upstream URL or host details.
                                transport_error = true;
                                upstream_ended = true;
                                continue;
                            }
                        }
                    }
                    _ = tx.closed() => break,
                }
            }

            for frame in pending_frames.drain(..) {
                let data = frame.data;
                let event_type = frame.event;

                // The upstream `[DONE]` marker ends the upstream stream, not
                // this one: later frames can still carry tool arguments, so
                // the marker is dropped and the OpenAI terminal is emitted
                // once at stream end.
                if data.trim() == "[DONE]" {
                    continue;
                }

                let mut event_json: serde_json::Value = match serde_json::from_str(&data) {
                    Ok(value) => value,
                    Err(_) => {
                        // Pass through raw data if parsing fails
                        let msg = format!("data: {}\n\n", data);
                        let _ = tx.send(Ok(Bytes::from(msg))).await;
                        continue;
                    }
                };

                if event_json.get("type").is_none() {
                    if let Some(t) = event_type.as_deref() {
                        event_json["type"] = serde_json::Value::String(t.to_string());
                    }
                }

                remap_anthropic_tool_call_index(
                    &mut event_json,
                    &mut tool_indices,
                    &mut next_tool_index,
                );

                let event_kind = event_json
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);

                // A repeated terminal must not produce a second usage chunk.
                // This is tracked separately from `[DONE]`: a `[DONE]` that
                // precedes the first `message_stop` must not discard that
                // stop's usage.
                if event_kind.as_deref() == Some("message_stop") {
                    if message_stop_seen {
                        continue;
                    }
                    message_stop_seen = true;
                }

                if event_kind.as_deref() == Some("message_start") {
                    response_id = event_json["message"]
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                    response_model = event_json["message"]
                        .get("model")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                }
                let event_usage = match event_kind.as_deref() {
                    Some("message_start") => Some(&event_json["message"]["usage"]),
                    Some("message_delta" | "message_stop") => Some(&event_json["usage"]),
                    _ => None,
                };
                if let Some(event_usage) = event_usage {
                    prompt_tokens = event_usage
                        .get("input_tokens")
                        .and_then(serde_json::Value::as_u64)
                        .or(prompt_tokens);
                    completion_tokens = event_usage
                        .get("output_tokens")
                        .and_then(serde_json::Value::as_u64)
                        .or(completion_tokens);
                    cached_tokens = event_usage
                        .get("cache_read_input_tokens")
                        .and_then(serde_json::Value::as_u64)
                        .or(cached_tokens);
                    reasoning_tokens = event_usage
                        .get("reasoning_tokens")
                        .and_then(serde_json::Value::as_u64)
                        .or(reasoning_tokens);
                }

                let mut transformed: serde_json::Value =
                    match transformer.transform_response(event_json) {
                        Ok(value) => value,
                        Err(_) => {
                            let msg = format!("data: {}\n\n", data);
                            let _ = tx.send(Ok(Bytes::from(msg))).await;
                            continue;
                        }
                    };

                if let Some(id) = response_id.as_deref() {
                    transformed["id"] = serde_json::Value::String(id.to_string());
                }
                if let Some(model) = response_model.as_deref() {
                    transformed["model"] = serde_json::Value::String(model.to_string());
                }

                if event_kind.as_deref() == Some("message_stop") {
                    if let (Some(prompt), Some(completion)) = (prompt_tokens, completion_tokens) {
                        let mut usage = serde_json::json!({
                            "prompt_tokens": prompt,
                            "completion_tokens": completion,
                            "total_tokens": prompt.saturating_add(completion)
                        });
                        if let Some(cached) = cached_tokens {
                            usage["prompt_tokens_details"] = serde_json::json!({
                                "cached_tokens": cached
                            });
                        }
                        if let Some(reasoning) = reasoning_tokens {
                            usage["completion_tokens_details"] = serde_json::json!({
                                "reasoning_tokens": reasoning
                            });
                        }
                        transformed["usage"] = usage;
                    }
                }

                let msg = format!(
                    "data: {}\n\n",
                    serde_json::to_string(&transformed).unwrap_or_default()
                );
                if tx.send(Ok(Bytes::from(msg))).await.is_err() {
                    return; // Receiver closed
                }
            }
        }

        if transport_error {
            let error_frame = serde_json::json!({
                "type": "error",
                "error": {
                    // Fixed generic text: the underlying transport error is
                    // logged server-side and can disclose internal upstream
                    // details if echoed to the client.
                    "message": "upstream stream read error",
                    "type": "server_error",
                    "code": "upstream_stream_error",
                },
            });
            let _ = tx
                .send(Ok(Bytes::from(format!(
                    "event: error\ndata: {}\n\n",
                    serde_json::to_string(&error_frame).unwrap_or_default()
                ))))
                .await;
            // No `data: [DONE]` terminal: the stream ended in an error, and
            // OpenAI-compatible clients treat `[DONE]` as a normal completion.
            return;
        }

        // One terminal, emitted after every upstream frame was forwarded.
        let _ = tx.send(Ok(Bytes::from("data: [DONE]\n\n"))).await;
    });

    super::types::reattach_request_guard(
        Response::from_parts(parts, Body::from_stream(ReceiverStream::new(rx))),
        request_guard,
    )
}

/// Handle OpenAI-format chat completion requests.
///
/// Converts to Anthropic format internally, processes the request,
/// then converts the response back to OpenAI format.
async fn handle_chat_completions_inner(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut request_body): Json<serde_json::Value>,
    native_responses_request: Option<serde_json::Value>,
) -> Response {
    let frontend_type = detect_frontend(&headers, &request_body);
    let passthrough = build_inbound_passthrough(&request_body, native_responses_request);
    strip_responses_passthrough_keys(&mut request_body);

    let codex_frontend = CodexFrontend::new();
    let internal_request = match codex_frontend.parse_request(request_body) {
        Ok(req) => req,
        Err(e) => {
            error!("Failed to parse OpenAI request: {}", e);
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": format!("Invalid request: {}", e)})),
            )
                .into_response();
        }
    };
    let stream_requested = internal_request.stream.unwrap_or(false);
    let anthropic_request = internal_request_to_anthropic_request(internal_request);
    let response = handle_messages_with_context(
        state,
        headers,
        anthropic_request,
        passthrough,
        frontend_type,
    )
    .await;

    if stream_requested {
        convert_anthropic_stream_response_to_openai(response).await
    } else {
        convert_anthropic_json_response_to_openai(response).await
    }
}

pub async fn handle_chat_completions(
    state: State<AppState>,
    headers: HeaderMap,
    request: Json<serde_json::Value>,
) -> Response {
    handle_chat_completions_inner(state, headers, request, None).await
}

pub(super) async fn handle_responses_chat_completions(
    state: State<AppState>,
    headers: HeaderMap,
    request: Json<serde_json::Value>,
    native_responses_request: serde_json::Value,
) -> Response {
    handle_chat_completions_inner(state, headers, request, Some(native_responses_request)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;

    #[tokio::test]
    async fn duplicate_message_stop_does_not_emit_after_done() {
        let body = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\",\"usage\":{\"output_tokens\":2}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\",\"usage\":{\"output_tokens\":2}}\n\n",
        );
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(body))
            .unwrap();

        let converted = convert_anthropic_stream_response_to_openai(response).await;
        let bytes = to_bytes(converted.into_body(), usize::MAX).await.unwrap();
        let output = String::from_utf8(bytes.to_vec()).unwrap();

        assert_eq!(output.matches("data: [DONE]").count(), 1);
        assert_eq!(output.matches("\"total_tokens\":3").count(), 1);
        assert!(output.ends_with("data: [DONE]\n\n"));
    }

    #[tokio::test]
    async fn redacted_thinking_block_converts_to_openai_shape() {
        // Muse's Messages-compatible surface returns opaque redacted_thinking
        // blocks. The typed parse used to reject them and leak the raw
        // Anthropic envelope to /v1/chat/completions clients.
        let body = serde_json::json!({
            "id": "msg_redacted_1",
            "type": "message",
            "role": "assistant",
            "model": "muse-spark-1.3",
            "content": [
                {"type": "redacted_thinking", "data": "opaque-reasoning-payload"},
                {"type": "text", "text": "META_MUSE_OK"}
            ],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": {"input_tokens": 10, "output_tokens": 7}
        });
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();

        let converted = convert_anthropic_json_response_to_openai(response).await;
        assert_eq!(converted.status(), StatusCode::OK);
        let bytes = to_bytes(converted.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["choices"][0]["message"]["content"], "META_MUSE_OK");
        assert_eq!(json["choices"][0]["finish_reason"], "stop");
        assert_eq!(json["model"], "muse-spark-1.3");
    }

    #[tokio::test]
    async fn pseudo_stream_keeps_one_response_identity() {
        let body = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"resp_original\",\"model\":\"muse\",\"usage\":{\"input_tokens\":1}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\",\"usage\":{\"output_tokens\":1}}\n\n",
        );
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(body))
            .unwrap();

        let converted = convert_anthropic_stream_response_to_openai(response).await;
        let bytes = to_bytes(converted.into_body(), usize::MAX).await.unwrap();
        let payload = String::from_utf8(bytes.to_vec()).unwrap();
        let ids: Vec<_> = payload
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|data| *data != "[DONE]")
            .map(|data| serde_json::from_str::<serde_json::Value>(data).unwrap()["id"].clone())
            .collect();

        assert!(!ids.is_empty());
        assert!(ids.iter().all(|id| id == "resp_original"));
    }

    fn data_chunks(output: &str) -> Vec<serde_json::Value> {
        output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|data| *data != "[DONE]")
            .map(|data| serde_json::from_str::<serde_json::Value>(data).unwrap())
            .collect()
    }

    fn tool_call_arguments(output: &str) -> String {
        let mut arguments = String::new();
        for chunk in data_chunks(output) {
            let Some(tool_calls) = chunk["choices"][0]["delta"]["tool_calls"].as_array() else {
                continue;
            };
            for call in tool_calls {
                if let Some(fragment) = call["function"]["arguments"].as_str() {
                    arguments.push_str(fragment);
                }
            }
        }
        arguments
    }

    fn tool_stream_body(last_frame_terminator: &str) -> String {
        [
            "event: message_start\n",
            r#"data: {"type":"message_start","message":{"id":"msg_1","model":"minimax","usage":{"input_tokens":1,"output_tokens":0}}}"#,
            "\n\n",
            "event: content_block_start\n",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"record_blob","input":{}}}"#,
            "\n\n",
            "event: content_block_delta\n",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"blob\":\"alpha-42\""}}"#,
            "\n\n",
            "event: message_stop\n",
            r#"data: {"type":"message_stop"}"#,
            "\n\n",
            "event: content_block_delta\n",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"}"}}"#,
            last_frame_terminator,
        ]
        .concat()
    }

    #[tokio::test]
    async fn late_input_json_delta_after_message_stop_is_forwarded() {
        let body = tool_stream_body("\n\n");
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(body))
            .unwrap();

        let converted = convert_anthropic_stream_response_to_openai(response).await;
        let bytes = to_bytes(converted.into_body(), usize::MAX).await.unwrap();
        let output = String::from_utf8(bytes.to_vec()).unwrap();

        assert_eq!(tool_call_arguments(&output), "{\"blob\":\"alpha-42\"}");
        assert_eq!(output.matches("data: [DONE]").count(), 1);
        assert!(output.ends_with("data: [DONE]\n\n"));
    }

    #[tokio::test]
    async fn final_frame_without_blank_line_terminator_is_recovered() {
        let body = tool_stream_body("\n");
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(body))
            .unwrap();

        let converted = convert_anthropic_stream_response_to_openai(response).await;
        let bytes = to_bytes(converted.into_body(), usize::MAX).await.unwrap();
        let output = String::from_utf8(bytes.to_vec()).unwrap();

        assert_eq!(tool_call_arguments(&output), "{\"blob\":\"alpha-42\"}");
        assert_eq!(output.matches("data: [DONE]").count(), 1);
        assert!(output.ends_with("data: [DONE]\n\n"));
    }

    #[tokio::test]
    async fn read_error_after_newline_terminated_tail_forwards_tail_then_cleanly_errors() {
        let body = tool_stream_body("\n");
        let stream = futures::stream::iter([
            Ok::<Bytes, std::io::Error>(Bytes::from(body)),
            Err(std::io::Error::other("connection reset")),
        ]);
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::from_stream(stream))
            .unwrap();

        let converted = convert_anthropic_stream_response_to_openai(response).await;
        let bytes = to_bytes(converted.into_body(), usize::MAX)
            .await
            .expect("a mid-stream transport error must not tear down the body");
        let output = String::from_utf8(bytes.to_vec()).unwrap();

        assert_eq!(tool_call_arguments(&output), "{\"blob\":\"alpha-42\"}");
        assert!(output.contains("event: error\n"));
        // The client-visible message is fixed and generic: the raw transport
        // error text may disclose internal upstream URL or host details.
        assert!(output.contains("\"message\":\"upstream stream read error\""));
        assert!(!output.contains("connection reset"));
        assert!(output.contains("\"code\":\"upstream_stream_error\""));
        // The errored stream must not be closed with a `[DONE]` terminal,
        // which OpenAI-compatible clients read as a normal completion.
        assert!(
            !output.contains("data: [DONE]"),
            "an errored stream must not emit `data: [DONE]`: {output}"
        );
    }

    #[tokio::test]
    async fn two_message_stop_events_emit_one_terminal() {
        let body = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
            "data: {\"type\":\"message_stop\",\"usage\":{\"output_tokens\":2}}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"record_blob\",\"input\":{}}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n",
            "data: {\"type\":\"message_stop\",\"usage\":{\"output_tokens\":2}}\n\n",
        );
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(body))
            .unwrap();

        let converted = convert_anthropic_stream_response_to_openai(response).await;
        let bytes = to_bytes(converted.into_body(), usize::MAX).await.unwrap();
        let output = String::from_utf8(bytes.to_vec()).unwrap();

        assert_eq!(output.matches("data: [DONE]").count(), 1);
        assert_eq!(output.matches("\"total_tokens\":3").count(), 1);
        assert!(output.contains("\"arguments\":\"{}\""));
        assert!(output.ends_with("data: [DONE]\n\n"));
    }

    #[tokio::test]
    async fn done_marker_before_message_stop_preserves_usage() {
        let body = concat!(
            "event: message_start\n",
            r#"data: {"type":"message_start","message":{"id":"msg_1","model":"m","usage":{"input_tokens":3,"output_tokens":0}}}"#,
            "\n\n",
            "data: [DONE]\n\n",
            "event: message_stop\n",
            r#"data: {"type":"message_stop","usage":{"input_tokens":3,"output_tokens":5}}"#,
            "\n\n",
        );
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(body))
            .unwrap();

        let converted = convert_anthropic_stream_response_to_openai(response).await;
        let bytes = to_bytes(converted.into_body(), usize::MAX).await.unwrap();
        let output = String::from_utf8(bytes.to_vec()).unwrap();

        let chunks = data_chunks(&output);
        let usage = chunks
            .iter()
            .filter_map(|chunk| chunk.get("usage"))
            .next_back()
            .expect("the message_stop usage chunk is emitted");
        assert_eq!(usage["prompt_tokens"], 3);
        assert_eq!(usage["completion_tokens"], 5);
        assert_eq!(output.matches("data: [DONE]").count(), 1);
    }

    #[tokio::test]
    async fn done_marker_before_trailing_delta_forwards_delta_first() {
        let body = concat!(
            "event: content_block_start\n",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"record_blob","input":{}}}"#,
            "\n\n",
            "event: content_block_delta\n",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"blob\":\"alpha-42\""}}"#,
            "\n\n",
            "data: [DONE]\n\n",
            "event: content_block_delta\n",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"}"}}"#,
            "\n\n",
        );
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(body))
            .unwrap();

        let converted = convert_anthropic_stream_response_to_openai(response).await;
        let bytes = to_bytes(converted.into_body(), usize::MAX).await.unwrap();
        let output = String::from_utf8(bytes.to_vec()).unwrap();

        assert_eq!(tool_call_arguments(&output), "{\"blob\":\"alpha-42\"}");
        assert_eq!(output.matches("data: [DONE]").count(), 1);
        assert!(output.ends_with("data: [DONE]\n\n"));
        let last_chunk = data_chunks(&output).pop().unwrap();
        assert_eq!(
            last_chunk["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "}"
        );
    }

    #[tokio::test]
    async fn json_only_message_stop_forwards_later_frames() {
        let body = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
            "data: {\"type\":\"message_stop\",\"usage\":{\"output_tokens\":2}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"late\"}}\n\n",
        );
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(body))
            .unwrap();

        let converted = convert_anthropic_stream_response_to_openai(response).await;
        let bytes = to_bytes(converted.into_body(), usize::MAX).await.unwrap();
        let output = String::from_utf8(bytes.to_vec()).unwrap();

        assert_eq!(output.matches("data: [DONE]").count(), 1);
        assert!(output.contains("late"));
        assert!(output.ends_with("data: [DONE]\n\n"));
    }

    #[tokio::test]
    async fn streaming_tool_calls_use_dense_indices_and_record_metadata_only_metrics() {
        let body = concat!(
            "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_dense_1\",\"name\":\"stream_exec_dense_one\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"cmd\\\":\\\"private-one\\\"}\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":4,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_dense_2\",\"name\":\"stream_exec_dense_two\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":4,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"cmd\\\":\\\"private-two\\\"}\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":4}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let response = Response::builder()
            .status(StatusCode::OK)
            .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from(body))
            .unwrap();

        let observed = crate::metrics::record_anthropic_response_tools_from_response(
            response,
            crate::frontend::FrontendType::ClaudeCode,
        )
        .await;
        let converted = convert_anthropic_stream_response_to_openai(observed).await;
        let output_bytes = to_bytes(converted.into_body(), usize::MAX).await.unwrap();
        let output = String::from_utf8_lossy(&output_bytes);
        let indices: std::collections::BTreeSet<u64> = output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|data| *data != "[DONE]")
            .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
            .flat_map(|event| {
                event
                    .pointer("/choices/0/delta/tool_calls")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            })
            .filter_map(|call| call.get("index").and_then(serde_json::Value::as_u64))
            .collect();
        assert_eq!(indices, std::collections::BTreeSet::from([0, 1]));

        let metrics_response = crate::metrics::tool_metrics_handler().await.into_response();
        let bytes = to_bytes(metrics_response.into_body(), usize::MAX)
            .await
            .unwrap();
        let raw = String::from_utf8_lossy(&bytes).to_string();
        let metrics: Vec<serde_json::Value> = serde_json::from_str(&raw).unwrap();
        for tool in ["stream_exec_dense_one", "stream_exec_dense_two"] {
            let entry = metrics
                .iter()
                .find(|entry| entry["tool"] == tool)
                .expect("streaming tool metric should exist");
            assert!(entry["response_calls"].as_u64().unwrap_or(0) >= 1);
            assert!(entry["avg_argument_bytes"].as_f64().unwrap_or(0.0) > 0.0);
        }
        assert!(!raw.contains("private-one"));
        assert!(!raw.contains("private-two"));
    }

    #[test]
    fn anthropic_content_indices_map_to_dense_tool_indices() {
        let mut tool_indices = HashMap::new();
        let mut next_tool_index = 0;
        let mut first_start = serde_json::json!({
            "type": "content_block_start",
            "index": 2,
            "content_block": {"type": "tool_use", "id": "call_1"}
        });
        let mut first_delta = serde_json::json!({
            "type": "content_block_delta",
            "index": 2,
            "delta": {"type": "input_json_delta", "partial_json": "{}"}
        });
        let mut second_start = serde_json::json!({
            "type": "content_block_start",
            "index": 4,
            "content_block": {"type": "tool_use", "id": "call_2"}
        });

        remap_anthropic_tool_call_index(&mut first_start, &mut tool_indices, &mut next_tool_index);
        remap_anthropic_tool_call_index(&mut first_delta, &mut tool_indices, &mut next_tool_index);
        remap_anthropic_tool_call_index(&mut second_start, &mut tool_indices, &mut next_tool_index);

        assert_eq!(first_start["index"], 0);
        assert_eq!(first_delta["index"], 0);
        assert_eq!(second_start["index"], 1);
    }
}

#[cfg(test)]
mod image_block_tests {
    use super::*;
    use serde_json::json;

    fn internal_with_content(content: serde_json::Value) -> crate::frontend::InternalRequest {
        crate::frontend::InternalRequest {
            model: "m".to_string(),
            messages: vec![crate::frontend::Message {
                role: "user".to_string(),
                content,
                tool_call_id: None,
            }],
            system: None,
            max_tokens: None,
            temperature: None,
            stream: None,
            tools: None,
            tool_choice: None,
            stop_sequences: None,
            extra_params: None,
        }
    }

    #[test]
    fn boundary_converts_openai_image_url_to_anthropic_image() {
        let internal = internal_with_content(json!([
            {"type": "text", "text": "look:"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]));
        let anthropic = internal_request_to_anthropic_request(internal);
        let blocks = anthropic.messages[0].content.as_array().unwrap();
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["source"]["type"], "base64");
        assert_eq!(blocks[1]["source"]["media_type"], "image/png");
        assert_eq!(blocks[1]["source"]["data"], "AAAA");
    }

    #[test]
    fn boundary_leaves_anthropic_image_blocks_untouched() {
        let content = json!([
            {"type": "text", "text": "hi"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
        ]);
        let internal = internal_with_content(content.clone());
        let anthropic = internal_request_to_anthropic_request(internal);
        assert_eq!(anthropic.messages[0].content, content);
    }

    #[test]
    fn boundary_leaves_plain_strings_and_text_arrays_untouched() {
        for content in [json!("plain"), json!([{"type": "text", "text": "a"}])] {
            let internal = internal_with_content(content.clone());
            let anthropic = internal_request_to_anthropic_request(internal);
            assert_eq!(anthropic.messages[0].content, content);
        }
    }

    #[test]
    fn build_inbound_passthrough_strips_spoofed_sentinel_keys() {
        let chat = json!({
            "model": "gpt-5",
            "messages": [{"role": "user", "content": "hi"}],
            "__ccr_responses_request": {"spoof": true},
            "__ccr_responses_response": {"spoof": true}
        });
        let responses = json!({
            "model": "gpt-5",
            "input": "hi",
            "__ccr_responses_request": {"nested_spoof": true},
            "__ccr_responses_response": {"nested_spoof": true}
        });

        let passthrough = build_inbound_passthrough(&chat, Some(responses));
        let openai_chat = passthrough.openai_chat.expect("openai_chat present");
        assert_eq!(openai_chat["model"], "gpt-5");
        assert!(openai_chat.get("__ccr_responses_request").is_none());
        assert!(openai_chat.get("__ccr_responses_response").is_none());

        let native = passthrough
            .native_responses
            .expect("native_responses present");
        assert_eq!(native["input"], "hi");
        assert!(native.get("__ccr_responses_request").is_none());
        assert!(native.get("__ccr_responses_response").is_none());

        let chat_only = build_inbound_passthrough(&chat, None);
        assert!(chat_only.native_responses.is_none());
    }

    #[test]
    fn internal_request_to_anthropic_request_maps_safe_controls_and_excludes_openai_fields() {
        let cases = [
            (json!("auto"), Some(json!({"type": "auto"}))),
            (json!("required"), Some(json!({"type": "any"}))),
            (
                json!({"type": "function", "function": {"name": "get_weather"}}),
                Some(json!({"type": "tool", "name": "get_weather"})),
            ),
            (
                json!({"type": "function", "name": "get_time"}),
                Some(json!({"type": "tool", "name": "get_time"})),
            ),
            (json!("none"), Some(json!({"type": "none"}))),
            (json!({"type": "none"}), Some(json!({"type": "none"}))),
            (json!({"type": "web_search"}), None),
        ];

        for (input_choice, expected_choice) in cases {
            let mut internal = internal_with_content(json!("hi"));
            internal.tool_choice = Some(input_choice.clone());
            internal.stop_sequences = Some(vec!["STOP".to_string(), "END".to_string()]);
            internal.extra_params = Some(json!({
                "top_p": 0.9,
                "reasoning_effort": "high",
                "reasoning": {"effort": "high"},
                "response_format": {"type": "json_object"},
                "seed": 42,
                "n": 2,
                "logit_bias": {"1": 5},
                "presence_penalty": 0.1,
                "frequency_penalty": 0.2,
                "user": "user-1",
                "parallel_tool_calls": true,
                "stream_options": {"include_usage": true},
                "__ccr_responses_request": {"spoof": true},
                "__ccr_responses_response": {"spoof": true}
            }));

            let anthropic = internal_request_to_anthropic_request(internal);
            assert_eq!(
                anthropic.extra.get("tool_choice").cloned(),
                expected_choice,
                "choice: {input_choice}"
            );
            assert_eq!(
                anthropic.extra.get("stop_sequences"),
                Some(&json!(["STOP", "END"]))
            );
            assert_eq!(anthropic.extra.get("top_p"), Some(&json!(0.9)));
            assert_eq!(anthropic.output_config, Some(json!({"effort": "high"})));

            let serialized = serde_json::to_value(&anthropic).unwrap();
            for forbidden in [
                "reasoning_effort",
                "reasoning",
                "response_format",
                "seed",
                "n",
                "logit_bias",
                "presence_penalty",
                "frequency_penalty",
                "user",
                "parallel_tool_calls",
                "stream_options",
                "__ccr_responses_request",
                "__ccr_responses_response",
            ] {
                assert!(
                    serialized.get(forbidden).is_none(),
                    "Anthropic wire JSON leaked forbidden field {forbidden}: {serialized}"
                );
            }
        }

        // Empty stop_sequences and non-numeric top_p are omitted.
        let mut empty_controls = internal_with_content(json!("hi"));
        empty_controls.stop_sequences = Some(vec![]);
        empty_controls.extra_params = Some(json!({"top_p": "not-a-number"}));
        let anthropic = internal_request_to_anthropic_request(empty_controls);
        assert!(anthropic.extra.get("stop_sequences").is_none());
        assert!(anthropic.extra.get("top_p").is_none());

        // parallel_tool_calls=false maps to disable_parallel_tool_use on non-"none" tool_choice.
        let mut no_parallel = internal_with_content(json!("hi"));
        no_parallel.tool_choice = Some(json!("auto"));
        no_parallel.extra_params = Some(json!({"parallel_tool_calls": false}));
        assert_eq!(
            internal_request_to_anthropic_request(no_parallel)
                .extra
                .get("tool_choice"),
            Some(&json!({"type": "auto", "disable_parallel_tool_use": true}))
        );
        let mut no_parallel_none = internal_with_content(json!("hi"));
        no_parallel_none.tool_choice = Some(json!("none"));
        no_parallel_none.extra_params = Some(json!({"parallel_tool_calls": false}));
        assert_eq!(
            internal_request_to_anthropic_request(no_parallel_none)
                .extra
                .get("tool_choice"),
            Some(&json!({"type": "none"}))
        );
        // Synthesizes {"type": "auto", "disable_parallel_tool_use": true} when tools exist and tool_choice is omitted.
        let mut no_parallel_synth = internal_with_content(json!("hi"));
        no_parallel_synth.tools = Some(vec![serde_json::from_value(json!({
            "name": "get_weather",
            "input_schema": {"type": "object"}
        }))
        .unwrap()]);
        no_parallel_synth.extra_params = Some(json!({"parallel_tool_calls": false}));
        assert_eq!(
            internal_request_to_anthropic_request(no_parallel_synth)
                .extra
                .get("tool_choice"),
            Some(&json!({"type": "auto", "disable_parallel_tool_use": true}))
        );
        // Without tools, parallel_tool_calls=false must not synthesize tool_choice.
        let mut no_parallel_no_tools = internal_with_content(json!("hi"));
        no_parallel_no_tools.extra_params = Some(json!({"parallel_tool_calls": false}));
        assert!(internal_request_to_anthropic_request(no_parallel_no_tools)
            .extra
            .get("tool_choice")
            .is_none());
        // Forced tool keeps its name and receives disable_parallel_tool_use.
        let mut no_parallel_forced = internal_with_content(json!("hi"));
        no_parallel_forced.tool_choice =
            Some(json!({"type": "function", "function": {"name": "get_weather"}}));
        no_parallel_forced.extra_params = Some(json!({"parallel_tool_calls": false}));
        assert_eq!(
            internal_request_to_anthropic_request(no_parallel_forced)
                .extra
                .get("tool_choice"),
            Some(&json!({
                "type": "tool",
                "name": "get_weather",
                "disable_parallel_tool_use": true
            }))
        );
    }
}
