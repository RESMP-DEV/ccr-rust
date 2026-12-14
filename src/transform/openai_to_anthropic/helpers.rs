// SPDX-License-Identifier: AGPL-3.0-or-later
//! Helper functions for OpenAI → Anthropic request/response transformation.

use anyhow::{anyhow, Result};
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Extract system messages from the messages array and combine them.
///
/// OpenAI: System messages are in the messages array with role="system"
/// Anthropic: System prompt is a top-level string field
///
/// Returns combined system content as a string (empty if no system messages).
pub(super) fn extract_system_messages(
    request_obj: &mut serde_json::Map<String, Value>,
) -> Result<String> {
    let mut system_parts = Vec::new();

    if let Some(messages) = request_obj.get_mut("messages") {
        if let Some(messages_array) = messages.as_array_mut() {
            for message in messages_array.iter() {
                if let Some(message_obj) = message.as_object() {
                    if let Some(role) = message_obj.get("role").and_then(|r| r.as_str()) {
                        if role == "system" {
                            // Extract content from system message
                            if let Some(content) = message_obj.get("content") {
                                let system_text = extract_text_content(content);
                                if !system_text.is_empty() {
                                    system_parts.push(system_text);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(system_parts.join("\n\n"))
}

/// Transform message content from OpenAI format to Anthropic format.
///
/// OpenAI: content can be a string or an array of content parts
/// Anthropic: content is always an array of content blocks
pub(super) fn transform_message_content_to_anthropic(
    message_obj: &mut serde_json::Map<String, Value>,
    next_generated_ordinal: &mut usize,
    generated_tool_ids: &mut Vec<String>,
) -> Result<()> {
    let tool_calls = message_obj.remove("tool_calls");
    let reasoning_blocks = message_obj.remove("reasoning_blocks");

    if let Some(content) = message_obj.get_mut("content") {
        match content {
            Value::String(text) => {
                // Convert string to single text block
                if text.is_empty() {
                    *content = Value::Array(Vec::new());
                } else {
                    *content = serde_json::json!([{
                        "type": "text",
                        "text": text
                    }]);
                }
            }
            Value::Null => {
                *content = Value::Array(Vec::new());
            }
            Value::Array(parts) => {
                // Already an array - convert OpenAI content parts to Anthropic blocks
                let mut blocks = Vec::new();
                for part in parts.iter() {
                    if let Some(part_obj) = part.as_object() {
                        if let Some(part_type) = part_obj.get("type").and_then(|t| t.as_str()) {
                            match part_type {
                                "text" => {
                                    blocks.push(serde_json::json!({
                                        "type": "text",
                                        "text": part_obj.get("text").and_then(|t| t.as_str()).unwrap_or("")
                                    }));
                                }
                                "image_url" => {
                                    // Convert OpenAI image_url to Anthropic image source
                                    if let Some(url) = part_obj
                                        .get("image_url")
                                        .and_then(|u| u.as_object())
                                        .and_then(|u| u.get("url"))
                                        .and_then(|u| u.as_str())
                                    {
                                        // Parse data URL if present
                                        if let Some(rest) = url.strip_prefix("data:") {
                                            let parts: Vec<&str> = rest.splitn(2, ';').collect();
                                            let media_type = parts.first().unwrap_or(&"image/jpeg");
                                            let data = parts
                                                .get(1)
                                                .and_then(|s| s.strip_prefix("base64,"))
                                                .unwrap_or("");
                                            blocks.push(serde_json::json!({
                                                "type": "image",
                                                "source": {
                                                    "type": "base64",
                                                    "media_type": media_type,
                                                    "data": data
                                                }
                                            }));
                                        } else {
                                            // URL-based image
                                            blocks.push(serde_json::json!({
                                                "type": "image",
                                                "source": {
                                                    "type": "url",
                                                    "url": url
                                                }
                                            }));
                                        }
                                    }
                                }
                                _ => {
                                    // Unknown type - include as-is
                                    blocks.push(part.clone());
                                }
                            }
                        }
                    } else if let Some(text) = part.as_str() {
                        blocks.push(serde_json::json!({
                            "type": "text",
                            "text": text
                        }));
                    }
                }
                if blocks.is_empty() {
                    blocks.push(serde_json::json!({
                        "type": "text",
                        "text": Value::Array(parts.clone()).to_string()
                    }));
                }
                *content = Value::Array(blocks);
            }
            _ => {
                // Other types - convert to string representation
                *content = serde_json::json!([{
                    "type": "text",
                    "text": content.to_string()
                }]);
            }
        }
    }

    if let Some(blocks) = reasoning_blocks {
        let thinking_blocks = blocks
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|block| thinking_block(&block))
            .collect::<Vec<_>>();
        if !thinking_blocks.is_empty() {
            if !message_obj.contains_key("content") {
                message_obj.insert("content".to_string(), Value::Array(Vec::new()));
            }
            let content = message_obj
                .get_mut("content")
                .expect("content should exist after insertion");
            if content.is_null() {
                *content = Value::Array(Vec::new());
            } else if let Value::String(text) = content {
                *content = serde_json::json!([{
                    "type": "text",
                    "text": text.clone()
                }]);
            } else if !content.is_array() {
                let rendered = content.to_string();
                *content = serde_json::json!([{
                    "type": "text",
                    "text": rendered
                }]);
            }
            if let Some(content_array) = content.as_array_mut() {
                for (index, block) in thinking_blocks.into_iter().enumerate() {
                    content_array.insert(index, block);
                }
            }
        }
    }

    // Convert assistant tool_calls payload into Anthropic tool_use content blocks.
    if let Some(tool_calls) = tool_calls {
        let tool_calls_array = match tool_calls {
            Value::Array(items) => items,
            _ => Vec::new(),
        };

        if !tool_calls_array.is_empty() {
            if !message_obj.contains_key("content") {
                message_obj.insert("content".to_string(), Value::Array(Vec::new()));
            }

            let content = message_obj
                .get_mut("content")
                .expect("content should exist after insertion");
            if content.is_null() {
                *content = Value::Array(Vec::new());
            } else if let Value::String(text) = content {
                *content = serde_json::json!([{
                    "type": "text",
                    "text": text.clone()
                }]);
            } else if !content.is_array() {
                let rendered = content.to_string();
                *content = serde_json::json!([{
                    "type": "text",
                    "text": rendered
                }]);
            }

            if let Some(content_array) = content.as_array_mut() {
                for tool_call in tool_calls_array {
                    let source_id = tool_call
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_string);
                    if let Some(tool_use_block) =
                        convert_openai_tool_call(&tool_call, *next_generated_ordinal)
                    {
                        if source_id.is_none() {
                            generated_tool_ids.push(
                                tool_use_block
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                            );
                        }
                        content_array.push(tool_use_block);
                        *next_generated_ordinal += 1;
                    }
                }
            }
        }
    }

    Ok(())
}

/// Convert an OpenAI `role: "tool"` message into Anthropic `tool_result` format.
pub(super) fn transform_tool_result_message_to_anthropic(
    message_obj: &mut serde_json::Map<String, Value>,
    generated_tool_ids: &mut Vec<String>,
) {
    let source_id = message_obj
        .get("tool_call_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let tool_use_id = message_obj
        .remove("tool_call_id")
        .and_then(|v| v.as_str().map(str::to_owned))
        .filter(|id| !id.is_empty())
        .or_else(|| {
            if generated_tool_ids.is_empty() {
                None
            } else {
                generated_tool_ids.first().cloned()
            }
        })
        .unwrap_or_else(|| "toolu_unknown".to_string());
    if source_id.is_none() && !generated_tool_ids.is_empty() {
        generated_tool_ids.remove(0);
    }

    let content = message_obj
        .remove("content")
        .map(|v| extract_text_content(&v))
        .unwrap_or_default();

    message_obj.insert("role".to_string(), Value::String("user".to_string()));
    message_obj.insert(
        "content".to_string(),
        serde_json::json!([{
            "type": "tool_result",
            "tool_use_id": tool_use_id,
            "content": content
        }]),
    );
}

/// Normalize OpenAI-style message fragments into Anthropic conversational turns.
///
/// Codex continuation history can contain blank assistant messages and one
/// assistant message per parallel tool call. Anthropic-compatible providers
/// require one assistant turn containing every tool_use and the immediately
/// following user turn containing every matching tool_result. Merged turns
/// intentionally carry Anthropic role/content semantics; source-only OpenAI
/// metadata is not forwarded because it is not part of the Messages request.
pub(super) fn normalize_anthropic_messages(messages: Vec<Value>) -> Vec<Value> {
    let mut normalized: Vec<Value> = Vec::with_capacity(messages.len());

    for message in messages {
        let Some(message_obj) = message.as_object() else {
            normalized.push(message);
            continue;
        };
        let role = message_obj
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();

        if role == "assistant" && is_blank_anthropic_message(message_obj) {
            continue;
        }

        let last_is_assistant_with_tool_use = normalized
            .last()
            .and_then(Value::as_object)
            .is_some_and(anthropic_message_has_tool_use);
        let current_is_assistant_with_tool_use =
            role == "assistant" && anthropic_message_has_tool_use(message_obj);
        let merge_with_last = normalized
            .last()
            .and_then(Value::as_object)
            .and_then(|last| last.get("role"))
            .and_then(Value::as_str)
            .is_some_and(|last_role| last_role == role)
            // Post-tool assistant text starts a subsequent turn so repair can
            // supply the missing user tool-result turn between them.
            && !(last_is_assistant_with_tool_use && !current_is_assistant_with_tool_use);

        if merge_with_last {
            let last = normalized.last_mut().expect("last message was checked");
            merge_anthropic_message_content(last, message_obj);
        } else {
            normalized.push(Value::Object(message_obj.clone()));
        }
    }

    repair_anthropic_tool_turns(normalized)
}

/// Repair structurally incomplete tool turns without inventing success.
///
/// A missing result becomes an explicit error `tool_result` so the provider
/// accepts the conversation and the model knows the client did not supply the
/// output. An unmatched incoming `tool_result` is retained as quoted text
/// rather than silently discarded.
fn repair_anthropic_tool_turns(messages: Vec<Value>) -> Vec<Value> {
    let mut repaired = Vec::with_capacity(messages.len() + 1);
    let mut messages = messages.into_iter().peekable();
    let mut previous_had_tool_turn = false;

    while let Some(mut message) = messages.next() {
        let expected_ids = assistant_tool_use_ids(&message);
        if expected_ids.is_empty() {
            if !previous_had_tool_turn {
                neutralize_unmatched_tool_results(&mut message);
            }
            repaired.push(message);
            previous_had_tool_turn = false;
            continue;
        }

        repaired.push(message);
        let next_is_user = messages
            .peek()
            .and_then(|next| next.get("role"))
            .and_then(Value::as_str)
            .is_some_and(|role| role == "user");
        if next_is_user {
            let needs_repair = messages
                .peek()
                .is_some_and(|next| !tool_results_are_complete_and_ordered(next, &expected_ids));
            if needs_repair {
                let mut result_message = messages.next().expect("peek confirmed a message");
                repair_user_tool_results(&mut result_message, &expected_ids);
                repaired.push(result_message);
            }
        } else if messages.peek().is_some() {
            repaired.push(synthetic_tool_results(&expected_ids));
        }
        previous_had_tool_turn = true;
    }

    repaired
}

fn anthropic_message_has_tool_use(message: &serde_json::Map<String, Value>) -> bool {
    message
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks
                .iter()
                .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        })
}

fn assistant_tool_use_ids(message: &Value) -> Vec<String> {
    let role_is_assistant = message
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|role| role == "assistant");
    if !role_is_assistant {
        return Vec::new();
    }

    let mut seen = std::collections::HashSet::new();
    message
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
                .filter_map(|block| block.get("id").and_then(Value::as_str))
                .filter(|id| seen.insert((*id).to_string()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn tool_results_are_complete_and_ordered(message: &Value, expected_ids: &[String]) -> bool {
    let Some(blocks) = message.get("content").and_then(Value::as_array) else {
        return false;
    };
    let expected = expected_ids
        .iter()
        .cloned()
        .collect::<std::collections::HashSet<_>>();
    let mut seen = std::collections::HashSet::new();
    let mut non_tool_started = false;

    for block in blocks {
        let is_tool_result = block
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|block_type| block_type == "tool_result");
        if is_tool_result {
            if non_tool_started || !block.is_object() {
                return false;
            }
            let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else {
                return false;
            };
            if !expected.contains(id) || !seen.insert(id.to_string()) {
                return false;
            }
        } else {
            non_tool_started = true;
            if !block.is_object() {
                return false;
            }
        }
    }

    expected_ids.iter().all(|id| seen.contains(id))
}

fn repair_user_tool_results(message: &mut Value, expected_ids: &[String]) {
    let Some(message_obj) = message.as_object_mut() else {
        return;
    };
    let content = message_obj
        .entry("content".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !content.is_array() {
        *content = Value::Array(vec![content.clone()]);
    }

    let Some(blocks) = content.as_array_mut() else {
        return;
    };
    let expected = expected_ids
        .iter()
        .cloned()
        .collect::<std::collections::HashSet<_>>();
    let mut seen = std::collections::HashSet::new();
    let mut results = Vec::new();
    let mut rest = Vec::new();
    for block in std::mem::take(blocks) {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            rest.push(normalize_non_tool_content_block(block));
            continue;
        }
        match block.get("tool_use_id").and_then(Value::as_str) {
            Some(id) if expected.contains(id) && seen.insert(id.to_string()) => {
                results.push(block);
            }
            _ => rest.push(unmatched_tool_result_text(&block)),
        }
    }

    let missing = expected_ids
        .iter()
        .filter(|id| !seen.contains(*id))
        .cloned()
        .collect::<Vec<_>>();
    results.extend(synthetic_tool_result_blocks(&missing));
    results.extend(rest);
    *blocks = results;
}

fn neutralize_unmatched_tool_results(message: &mut Value) {
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return;
    }
    let Some(message_obj) = message.as_object_mut() else {
        return;
    };
    let Some(content) = message_obj.get_mut("content") else {
        return;
    };
    let Some(blocks) = content.as_array_mut() else {
        return;
    };
    for block in blocks.iter_mut() {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        *block = unmatched_tool_result_text(block);
    }
}

fn normalize_non_tool_content_block(block: Value) -> Value {
    if block.is_object() {
        return block;
    }
    serde_json::json!({
        "type": "text",
        "text": extract_text_content(&block),
    })
}

fn synthetic_tool_results(ids: &[String]) -> Value {
    serde_json::json!({
        "role": "user",
        "content": synthetic_tool_result_blocks(ids),
    })
}

fn synthetic_tool_result_blocks(ids: &[String]) -> Vec<Value> {
    ids.iter()
        .map(|id| {
            serde_json::json!({
                "type": "tool_result",
                "tool_use_id": id,
                "content": "CCR_TOOL_RESULT_MISSING: the client continuation omitted this tool output",
                "is_error": true,
            })
        })
        .collect()
}

fn unmatched_tool_result_text(block: &Value) -> Value {
    let id = block
        .get("tool_use_id")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    serde_json::json!({
        "type": "text",
        "text": format!("Unmatched tool result {id}: {}", extract_text_content(block.get("content").unwrap_or(&Value::Null))),
    })
}

fn is_blank_anthropic_message(message: &serde_json::Map<String, Value>) -> bool {
    match message.get("content") {
        Some(Value::Array(blocks)) => blocks.iter().all(|block| {
            block.as_object().is_some_and(|obj| {
                obj.get("type").and_then(Value::as_str) == Some("text")
                    && obj
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.trim().is_empty())
            })
        }),
        Some(Value::String(text)) => text.trim().is_empty(),
        Some(Value::Null) | None => true,
        Some(_) => false,
    }
}

fn merge_anthropic_message_content(
    target: &mut Value,
    additional: &serde_json::Map<String, Value>,
) {
    let target_obj = target
        .as_object_mut()
        .expect("target message must be an object");
    let target_content = target_obj
        .entry("content".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !target_content.is_array() {
        *target_content = serde_json::json!([target_content.clone()]);
    }

    let Some(target_blocks) = target_content.as_array_mut() else {
        return;
    };
    match additional.get("content") {
        Some(Value::Array(blocks)) => target_blocks.extend(blocks.iter().cloned()),
        Some(Value::String(text)) if !text.is_empty() => target_blocks.push(serde_json::json!({
            "type": "text",
            "text": text
        })),
        Some(Value::Null) | None => {}
        Some(other) => target_blocks.push(other.clone()),
    }
}

/// Extract plain text from content that may be a string, block array, or object.
pub(super) fn extract_text_content(content: &Value) -> String {
    match content {
        Value::String(text) => text.to_string(),
        Value::Array(parts) => {
            let mut texts = Vec::new();
            for part in parts {
                if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                    texts.push(text.to_string());
                } else if let Some(text) = part.as_str() {
                    texts.push(text.to_string());
                }
            }
            if texts.is_empty() {
                content.to_string()
            } else {
                texts.join("\n\n")
            }
        }
        Value::Object(obj) => obj
            .get("text")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| content.to_string()),
        Value::Null => String::new(),
        _ => content.to_string(),
    }
}

pub(super) fn default_input_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {}
    })
}

/// Map OpenAI finish_reason to Anthropic stop_reason.
///
/// Mappings:
/// - `stop` → `end_turn`
/// - `length` → `max_tokens`
/// - `tool_calls` → `tool_use`
/// - `content_filter` → `stop_sequence` (fallback for safety filters)
/// - `error` → `end_turn` (treat as normal stop for error cases)
pub(super) fn map_openai_finish_reason(openai_reason: &str) -> &str {
    match openai_reason {
        "stop" => "end_turn",
        "length" => "max_tokens",
        "tool_calls" => "tool_use",
        "content_filter" => "stop_sequence",
        "error" => "end_turn",
        _ => "end_turn", // Default fallback
    }
}

/// Transform OpenAI message content to Anthropic format.
///
/// OpenAI message content can be:
/// - A simple string: "Hello world"
/// - An array of content blocks (for multimodal): [{"type": "text", "text": "..."}, ...]
///
/// Anthropic always uses an array of content blocks.
pub(super) fn transform_openai_content(message: &Value) -> Result<Option<Vec<Value>>> {
    match message.get("content") {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(vec![serde_json::json!({
            "type": "text",
            "text": text
        })])),
        Some(Value::Array(blocks)) => {
            let anthropic_blocks: Result<Vec<Value>, _> =
                blocks.iter().map(convert_openai_content_block).collect();
            Ok(Some(anthropic_blocks?))
        }
        Some(other) => Err(anyhow!("Unexpected content type: {}", other)),
    }
}

/// Convert a single OpenAI content block to Anthropic format.
///
/// Handles:
/// - Text blocks: {"type": "text", "text": "..."}
/// - Image blocks: {"type": "image_url", "image_url": {"url": "..."}}
pub(super) fn convert_openai_content_block(block: &Value) -> Result<Value> {
    let block_type = block
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Content block missing 'type'"))?;

    match block_type {
        "text" => Ok(serde_json::json!({
            "type": "text",
            "text": block.get("text").and_then(|v| v.as_str()).unwrap_or("")
        })),
        "image_url" => {
            let url = block
                .get("image_url")
                .and_then(|img| img.get("url"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("Image block missing 'url'"))?;

            // Parse data URL if present
            let (media_type, data) = if let Some(rest) = url.strip_prefix("data:") {
                let parts: Vec<&str> = rest.splitn(2, ';').collect();
                let media_type = parts.first().unwrap_or(&"image/jpeg");
                let data = parts
                    .get(1)
                    .and_then(|s| s.strip_prefix("base64,"))
                    .unwrap_or("");
                (*media_type, data)
            } else {
                // URL-based image
                return Ok(serde_json::json!({
                    "type": "image",
                    "source": {
                        "type": "url",
                        "url": url
                    }
                }));
            };

            Ok(serde_json::json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": media_type,
                    "data": data
                }
            }))
        }
        _ => Err(anyhow!("Unsupported content block type: {}", block_type)),
    }
}

/// Convert an OpenAI tool call to an Anthropic tool_use content block.
///
/// OpenAI format:
/// ```json
/// {
///   "id": "call_abc123",
///   "type": "function",
///   "function": {
///     "name": "tool_name",
///     "arguments": "{\"key\": \"value\"}"
///   }
/// }
/// ```
///
/// Anthropic format:
/// ```json
/// {
///   "type": "tool_use",
///   "id": "toolu_abc123",
///   "name": "tool_name",
///   "input": {"key": "value"}
/// }
/// ```
pub(super) fn convert_openai_tool_call(tool_call: &Value, ordinal: usize) -> Option<Value> {
    let function = tool_call.get("function")?;
    let name = function
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())?;
    let input = match function.get("arguments") {
        Some(value @ Value::Object(_)) => value.clone(),
        Some(Value::String(arguments_str)) => {
            let parsed = serde_json::from_str::<Value>(arguments_str).unwrap_or(Value::Null);
            if parsed.is_object() {
                parsed
            } else {
                serde_json::json!({ "ccr_invalid_arguments": arguments_str })
            }
        }
        _ => serde_json::json!({}),
    };

    // Get a tool ID, or derive a stable request-local ID for an idless call.
    let id = tool_call
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| generated_tool_id(name, &input.to_string(), ordinal));

    Some(serde_json::json!({
        "type": "tool_use",
        "id": id,
        "name": name,
        "input": input
    }))
}

fn generated_tool_id(name: &str, arguments: &str, ordinal: usize) -> String {
    let mut hasher = DefaultHasher::new();
    (name, arguments, ordinal).hash(&mut hasher);
    format!("toolu_{:016x}", hasher.finish())
}

/// One Anthropic `thinking` content block from a provider block that carries
/// thinking text, with its signature when the provider sent one.
pub(crate) fn thinking_block(block: &Value) -> Option<Value> {
    let thinking = block.get("thinking")?.as_str()?.to_string();
    if thinking.is_empty() {
        return None;
    }
    let mut value = serde_json::json!({
        "type": "thinking",
        "thinking": thinking
    });
    if let Some(signature) = block
        .get("signature")
        .and_then(Value::as_str)
        .filter(|signature| !signature.is_empty())
    {
        value["signature"] = Value::String(signature.to_string());
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_reasoning_blocks_replay_before_tool_use() {
        let mut message = serde_json::json!({
            "role": "assistant",
            "content": "",
            "reasoning_blocks": [
                {"thinking": "Select the tool.", "signature": "sig-1"}
            ],
            "tool_calls": [{
                "id": "call_1",
                "function": {"name": "get_weather", "arguments": "{}"}
            }]
        });
        let message_obj = message
            .as_object_mut()
            .expect("message should be an object");
        let mut ordinal = 0;
        let mut generated_ids = Vec::new();
        transform_message_content_to_anthropic(message_obj, &mut ordinal, &mut generated_ids)
            .unwrap();

        let blocks = message_obj["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["thinking"], "Select the tool.");
        assert_eq!(blocks[0]["signature"], "sig-1");
        assert_eq!(blocks[1]["type"], "tool_use");
        assert_eq!(blocks[1]["id"], "call_1");
        assert!(!message_obj.contains_key("reasoning_blocks"));
    }

    #[test]
    fn assistant_tool_use_ids_deduplicates_repeated_ids() {
        let message = serde_json::json!({
            "role": "assistant",
            "content": [
                {"type": "tool_use", "id": "call_same", "name": "probe", "input": {}},
                {"type": "tool_use", "id": "call_same", "name": "probe", "input": {}}
            ]
        });
        assert_eq!(assistant_tool_use_ids(&message), vec!["call_same"]);
    }

    #[test]
    fn complete_ordered_tool_results_are_detected() {
        let message = serde_json::json!({
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": "call_complete", "content": "result"},
                {"type": "text", "text": "continue"}
            ]
        });
        assert!(tool_results_are_complete_and_ordered(
            &message,
            &["call_complete".to_string()]
        ));
    }

    #[test]
    fn object_tool_arguments_are_preserved_directly() {
        let tool_call = serde_json::json!({
            "id": "call_object_args",
            "function": {"name": "probe", "arguments": {"ok": true}}
        });
        let converted = convert_openai_tool_call(&tool_call, 0).expect("named call must convert");
        assert_eq!(converted["input"], serde_json::json!({"ok": true}));
    }

    #[test]
    fn malformed_tool_arguments_remain_a_paired_tool_use() {
        let tool_call = serde_json::json!({
            "id": "call_bad_json",
            "function": {"name": "probe", "arguments": "{truncated"}
        });
        let converted =
            convert_openai_tool_call(&tool_call, 0).expect("tool call must remain paired");
        assert_eq!(converted["type"], "tool_use");
        assert_eq!(converted["id"], "call_bad_json");
        assert_eq!(converted["input"]["ccr_invalid_arguments"], "{truncated");
    }

    #[test]
    fn repair_user_tool_results_wraps_raw_string_content() {
        let mut message = serde_json::json!({
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": "call_a", "content": "ok"},
                "continue"
            ]
        });
        repair_user_tool_results(&mut message, &["call_a".to_string()]);
        let blocks = message["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "tool_result");
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[1]["text"], "continue");
    }
}
