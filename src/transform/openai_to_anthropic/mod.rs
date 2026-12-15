// SPDX-License-Identifier: AGPL-3.0-or-later
//! OpenAI to Anthropic format transformer.
//!
//! Converts OpenAI API format requests and responses to Anthropic API format.
//! Handles:
//! - Request: /v1/chat/completions → /v1/messages format conversion
//! - System role message → top-level system field
//! - Messages array content blocks → Anthropic content format
//! - Tools (function format) → Anthropic input_schema format
//! - Response: choices array → message format
//! - Tool calls → tool_use content blocks

pub(crate) mod helpers;
use helpers::*;

use crate::transformer::Transformer;
use anyhow::{anyhow, Result};
use serde_json::Value;
use tracing::debug;

/// OpenAI to Anthropic transformer.
///
/// Converts OpenAI API format requests and responses to Anthropic API format.
/// This is the reverse of AnthropicToOpenaiTransformer.
///
/// Request Transformations:
/// - System message(s) → top-level `system` field
/// - Content: string/array → Anthropic content blocks
/// - Tools: `function` wrapper → `input_schema` format
/// - Tool choice: OpenAI format → Anthropic format
/// - Remove OpenAI-specific fields (n, stop, etc.)
///
/// Response Transformations:
/// - `choices[0].message` → message fields
/// - `finish_reason` mapping: stop→end_turn, length→max_tokens, tool_calls→tool_use
/// - Tool calls → tool_use content blocks
#[derive(Debug, Clone)]
pub struct OpenAiToAnthropicTransformer;

impl Transformer for OpenAiToAnthropicTransformer {
    fn name(&self) -> &str {
        "openai-to-anthropic"
    }

    fn supports_frame_shape(&self, frame: &Value) -> bool {
        // This transformer converts a complete OpenAI response, not a
        // streaming chunk: a chunk has no `message` to convert.
        frame
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
            .and_then(|choice| choice.get("message"))
            .is_some()
    }

    fn transform_request(&self, mut request: Value) -> Result<Value> {
        let request_obj = request
            .as_object_mut()
            .ok_or_else(|| anyhow!("Request must be a JSON object"))?;

        // Extract system messages and convert to top-level system field
        let system_content = extract_system_messages(request_obj)?;
        if !system_content.is_empty() {
            request_obj.insert("system".to_string(), Value::String(system_content));
        }

        // Transform messages from OpenAI format to Anthropic format
        if let Some(messages) = request_obj.get_mut("messages") {
            if let Some(messages_array) = messages.as_array_mut() {
                // Filter out system messages (already extracted) and transform content
                let mut transformed_messages = Vec::new();
                let mut next_generated_ordinal = 0;
                let mut generated_tool_ids = Vec::new();
                for message in messages_array.iter_mut() {
                    if let Some(message_obj) = message.as_object_mut() {
                        // Skip system messages - they're now in the top-level system field.
                        // Convert OpenAI tool result messages into Anthropic tool_result blocks.
                        if let Some(role) = message_obj.get("role").and_then(|r| r.as_str()) {
                            if role == "system" {
                                continue;
                            }
                            if role == "tool" {
                                transform_tool_result_message_to_anthropic(
                                    message_obj,
                                    &mut generated_tool_ids,
                                );
                                transformed_messages.push(message.clone());
                                continue;
                            }
                        }

                        // Transform message content
                        transform_message_content_to_anthropic(
                            message_obj,
                            &mut next_generated_ordinal,
                            &mut generated_tool_ids,
                        )?;
                        transformed_messages.push(message.clone());
                    }
                }
                *messages_array = normalize_anthropic_messages(transformed_messages);
            }
        }

        // Transform tools from OpenAI format to Anthropic format
        if let Some(tools) = request_obj.get_mut("tools") {
            if let Some(tools_array) = tools.as_array_mut() {
                for tool in tools_array {
                    if let Some(tool_obj) = tool.as_object_mut() {
                        // OpenAI: {"type": "function", "function": {"name": "...", "description": "...", "parameters": {...}}}
                        // Anthropic: {"name": "...", "description": "...", "input_schema": {...}}
                        if let Some(function) = tool_obj.remove("function") {
                            if let Some(func_obj) = function.as_object() {
                                let mut new_tool = serde_json::Map::new();

                                if let Some(name) = func_obj.get("name") {
                                    new_tool.insert("name".to_string(), name.clone());
                                }
                                if let Some(description) = func_obj.get("description") {
                                    new_tool.insert("description".to_string(), description.clone());
                                }
                                new_tool.insert(
                                    "input_schema".to_string(),
                                    func_obj
                                        .get("parameters")
                                        .cloned()
                                        .unwrap_or_else(default_input_schema),
                                );

                                // Replace the tool object contents with new tool
                                tool_obj.clear();
                                for (k, v) in new_tool {
                                    tool_obj.insert(k, v);
                                }
                            }
                        }
                    }
                }
            }
        }

        // Transform tool_choice from OpenAI to Anthropic format
        let mut remove_tool_choice = false;
        if let Some(tool_choice) = request_obj.get_mut("tool_choice") {
            match tool_choice {
                // OpenAI: {"type": "function", "function": {"name": "..."}}
                // Anthropic: {"type": "tool", "name": "..."}
                Value::Object(map)
                    if map.get("type").and_then(|v| v.as_str()) == Some("function") =>
                {
                    if let Some(name) = map
                        .get("function")
                        .and_then(|f| f.as_object())
                        .and_then(|f| f.get("name"))
                        .cloned()
                    {
                        *tool_choice = serde_json::json!({
                            "type": "tool",
                            "name": name
                        });
                    } else {
                        remove_tool_choice = true;
                    }
                }
                // OpenAI: "required" → Anthropic: "any"
                Value::String(s) if s == "required" => {
                    *tool_choice = Value::String("any".to_string());
                }
                // OpenAI: "none" has no direct Anthropic equivalent. Drop it.
                Value::String(s) if s == "none" => {
                    remove_tool_choice = true;
                }
                // "auto" and Anthropic-style choices can pass through unchanged.
                _ => {}
            }
        }
        if remove_tool_choice {
            request_obj.remove("tool_choice");
        }

        // Remove OpenAI-specific fields that don't exist in Anthropic format
        request_obj.remove("n"); // Anthropic doesn't support multiple completions
        request_obj.remove("logprobs");
        request_obj.remove("top_logprobs");
        request_obj.remove("logit_bias");
        request_obj.remove("response_format");
        request_obj.remove("seed");

        // Convert 'stop' to 'stop_sequences'
        if let Some(stop) = request_obj.remove("stop") {
            request_obj.insert("stop_sequences".to_string(), stop);
        }

        // OpenAI may send either max_tokens or max_completion_tokens.
        // Convert max_completion_tokens to max_tokens if present.
        // If neither is present, let the API handle it - no artificial caps.
        if !request_obj.contains_key("max_tokens") {
            if let Some(max_completion_tokens) = request_obj.remove("max_completion_tokens") {
                request_obj.insert("max_tokens".to_string(), max_completion_tokens);
            }
        } else {
            // Prevent duplicate limits after conversion.
            request_obj.remove("max_completion_tokens");
        }

        debug!("transformed OpenAI request to Anthropic format");

        Ok(request)
    }

    fn transform_response(&self, openai_response: Value) -> Result<Value> {
        // An upstream may already speak Anthropic format; pass it through
        // untouched instead of failing on the missing OpenAI `choices` array.
        let already_anthropic = openai_response.get("choices").is_none()
            && openai_response.get("type").and_then(Value::as_str) == Some("message")
            && matches!(openai_response.get("content"), Some(Value::Array(_)));
        if already_anthropic {
            return Ok(openai_response);
        }

        // Extract the first choice (OpenAI can return multiple)
        let choice = openai_response
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|a| a.first())
            .ok_or_else(|| anyhow!("OpenAI response missing 'choices' array or empty"))?;

        let message = choice
            .get("message")
            .ok_or_else(|| anyhow!("OpenAI choice missing 'message' field"))?;

        let id = openai_response
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("msg_unknown");

        let openai_finish_reason = choice
            .get("finish_reason")
            .and_then(|v| v.as_str())
            .unwrap_or("stop");

        let stop_reason = map_openai_finish_reason(openai_finish_reason);

        // Transform content
        let content = transform_openai_content(message)?;

        // Handle tool calls if present
        let content = if let Some(tool_calls) = message.get("tool_calls").and_then(|t| t.as_array())
        {
            let mut content_blocks = content.unwrap_or_default();
            let mut generated_ordinal = 0;
            for tool_call in tool_calls {
                if let Some(block) = convert_openai_tool_call(tool_call, generated_ordinal) {
                    content_blocks.push(block);
                    generated_ordinal += 1;
                }
            }
            content_blocks
        } else if let Some(c) = content {
            c
        } else {
            // Default content if none provided
            vec![serde_json::json!({
                "type": "text",
                "text": ""
            })]
        };

        // Build Anthropic format response
        let mut anthropic_response = serde_json::json!({
            "id": id,
            "type": "message",
            "role": "assistant",
            "content": content,
            "stop_reason": stop_reason,
        });

        // Copy usage if present
        if let Some(usage) = openai_response.get("usage") {
            anthropic_response["usage"] = usage.clone();
        }

        // Copy model if present
        if let Some(model) = openai_response.get("model") {
            anthropic_response["model"] = model.clone();
        }

        debug!(
            from = openai_finish_reason,
            to = stop_reason,
            "transformed OpenAI finish reason to Anthropic"
        );

        Ok(anthropic_response)
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests;
