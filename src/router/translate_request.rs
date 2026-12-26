// SPDX-License-Identifier: AGPL-3.0-or-later
use super::types::*;
use tracing::debug;

// ============================================================================
// Request Translation: Anthropic -> OpenAI
// ============================================================================

/// Convert Anthropic message content to OpenAI content format.
///
/// Preserves multimodal blocks where possible:
/// - text blocks => OpenAI text blocks
/// - image blocks => OpenAI image_url blocks
/// - thinking blocks => rendered inline as text for compatibility
pub(super) fn normalize_message_content(content: &serde_json::Value) -> serde_json::Value {
    match content {
        serde_json::Value::String(s) => serde_json::Value::String(s.clone()),
        serde_json::Value::Array(arr) => {
            let mut openai_blocks = Vec::new();
            let mut text_fallback = String::new();
            for block in arr {
                let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
                match block_type {
                    "text" => {
                        if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                            openai_blocks.push(serde_json::json!({
                                "type": "text",
                                "text": text
                            }));
                        }
                    }
                    "image" => {
                        if let Some(source) = block.get("source") {
                            if let Some(data) = source.get("data").and_then(|v| v.as_str()) {
                                let media_type = source
                                    .get("media_type")
                                    .and_then(|m| m.as_str())
                                    .unwrap_or("image/jpeg");
                                openai_blocks.push(serde_json::json!({
                                    "type": "image_url",
                                    "image_url": {
                                        "url": format!("data:{};base64,{}", media_type, data)
                                    }
                                }));
                            } else if let Some(url) = source.get("url").and_then(|v| v.as_str()) {
                                openai_blocks.push(serde_json::json!({
                                    "type": "image_url",
                                    "image_url": {
                                        "url": url
                                    }
                                }));
                            }
                        }
                    }
                    "image_url" => {
                        // OpenAI-style image block already in OpenAI form
                        // (arrives here from Codex/chat frontends whose raw
                        // content was kept). Preserve it instead of letting
                        // the unknown-block fallback stringify the payload
                        // as text, and normalize the shorthand string form
                        // into the object the Chat Completions contract
                        // requires.
                        let mut normalized = block.clone();
                        if let Some(url) = normalized
                            .get("image_url")
                            .and_then(serde_json::Value::as_str)
                        {
                            normalized["image_url"] = serde_json::json!({ "url": url });
                        }
                        openai_blocks.push(normalized);
                    }
                    "thinking" => {
                        if let Some(thinking) = block.get("thinking").and_then(|t| t.as_str()) {
                            if !text_fallback.is_empty() {
                                text_fallback.push_str("\n\n");
                            }
                            text_fallback.push_str("<thinking>");
                            text_fallback.push_str(thinking);
                            text_fallback.push_str("</thinking>");
                        }
                    }
                    "redacted_thinking" => {
                        // Opaque encrypted reasoning payload cannot be rendered as readable
                        // text on OpenAI surfaces; drop it rather than stringifying JSON.
                    }
                    _ => {
                        if !text_fallback.is_empty() {
                            text_fallback.push('\n');
                        }
                        text_fallback.push_str(&block.to_string());
                    }
                }
            }

            let text_only_blocks = !openai_blocks.is_empty()
                && text_fallback.is_empty()
                && openai_blocks
                    .iter()
                    .all(|block| block.get("type").and_then(|t| t.as_str()) == Some("text"));

            if text_only_blocks {
                let concatenated_text = openai_blocks
                    .iter()
                    .filter_map(|block| block.get("text").and_then(|t| t.as_str()))
                    .collect::<String>();
                serde_json::Value::String(concatenated_text)
            } else if openai_blocks.is_empty() {
                serde_json::Value::String(text_fallback)
            } else {
                if !text_fallback.is_empty() {
                    openai_blocks.push(serde_json::json!({
                        "type": "text",
                        "text": text_fallback
                    }));
                }
                serde_json::Value::Array(openai_blocks)
            }
        }
        _ => content.clone(),
    }
}

pub(super) fn has_nonempty_content(content: &serde_json::Value) -> bool {
    match content {
        serde_json::Value::Null => false,
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        serde_json::Value::Object(o) => !o.is_empty(),
        _ => true,
    }
}

/// Convert an OpenAI-style `image_url` content block into the Anthropic
/// `image` block form. `"image_url"` may be a plain string or an object
/// with a `url` field (the OpenAI chat-completions shape). Returns `None`
/// for anything that is not an OpenAI image block.
///
/// `data:<media_type>;base64,<payload>` sources become Anthropic base64
/// sources; every other URL becomes an Anthropic url source.
pub(super) fn openai_image_block_to_anthropic(
    block: &serde_json::Value,
) -> Option<serde_json::Value> {
    if block.get("type").and_then(|t| t.as_str()) != Some("image_url") {
        return None;
    }
    let image_url = block.get("image_url")?;
    let url = image_url
        .as_str()
        .or_else(|| image_url.get("url").and_then(|u| u.as_str()))?;
    if let Some(rest) = url.strip_prefix("data:") {
        if let Some((raw_media_type, data)) = rest.split_once(";base64,") {
            if !data.is_empty() {
                // Anthropic accepts only bare image media types; strip data
                // URL parameters (e.g. `image/png;charset=utf-8`) and
                // normalize the common `image/jpg` alias.
                let bare_media_type = raw_media_type.split(';').next().unwrap_or("").trim();
                let media_type = match bare_media_type {
                    "" => "image/jpeg",
                    "image/jpg" => "image/jpeg",
                    other => other,
                };
                return Some(serde_json::json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": media_type,
                        "data": data
                    }
                }));
            }
        }
    }
    Some(serde_json::json!({
        "type": "image",
        "source": {
            "type": "url",
            "url": url
        }
    }))
}

/// Convert Anthropic tool format to OpenAI tool format.
///
/// Anthropic: `{name, description, input_schema}`
/// OpenAI: `{type: "function", function: {name, description, parameters}}`
pub(super) fn convert_anthropic_tools_to_openai(
    tools: &Option<Vec<serde_json::Value>>,
) -> Option<Vec<serde_json::Value>> {
    tools.as_ref().map(|tool_list| {
        tool_list
            .iter()
            .map(|tool| {
                // Check if already in OpenAI format (has "type": "function")
                if tool.get("type").and_then(|t| t.as_str()) == Some("function") {
                    return tool.clone();
                }

                // Convert from Anthropic format to OpenAI format
                let name = tool.get("name").cloned().unwrap_or(serde_json::Value::Null);
                let description = tool.get("description").cloned();
                let parameters = tool
                    .get("input_schema")
                    .cloned()
                    .unwrap_or(serde_json::json!({"type": "object", "properties": {}}));

                let mut function = serde_json::json!({
                    "name": name,
                    "parameters": parameters,
                });

                if let Some(desc) = description {
                    function["description"] = desc;
                }

                serde_json::json!({
                    "type": "function",
                    "function": function,
                })
            })
            .collect()
    })
}

/// Translate Anthropic request format to OpenAI format.
pub(super) fn translate_request_anthropic_to_openai(
    anthropic_req: &AnthropicRequest,
    model: &str,
) -> OpenAIRequest {
    debug!(
        model,
        message_count = anthropic_req.messages.len(),
        "translating Anthropic request to OpenAI format"
    );
    let mut messages: Vec<OpenAIMessage> = Vec::new();
    let model_lower = model.to_lowercase();
    let is_reasoning_model = model_lower.contains("reasoner")
        || model_lower.contains("r1")
        || model_lower.contains("thinking");
    let is_deepseek = model_lower.contains("deepseek");

    // Handle system prompt: Anthropic has it as a top-level field,
    // OpenAI expects it as the first message with role "system"
    if let Some(system) = &anthropic_req.system {
        let system_content = match system {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Array(arr) => {
                let mut result = String::new();
                for block in arr {
                    if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                        if !result.is_empty() {
                            result.push('\n');
                        }
                        result.push_str(text);
                    }
                }
                result
            }
            _ => system.to_string(),
        };

        if !system_content.is_empty() {
            messages.push(OpenAIMessage {
                role: "system".to_string(),
                content: Some(serde_json::Value::String(system_content)),
                reasoning_content: None,
                reasoning_blocks: None,
                tool_call_id: None,
                is_error: None,
                tool_calls: None,
            });
        }
    }

    // Convert user and assistant messages
    for msg in &anthropic_req.messages {
        let role = match msg.role.as_str() {
            "human" | "user" => "user",
            "assistant" => "assistant",
            r => r,
        };

        // Handle tool_result blocks in user messages
        if let Some(arr) = msg.content.as_array() {
            for block in arr {
                if block.get("type").and_then(|t| t.as_str()) == Some("tool_result") {
                    // Extract content and tool_use_id from tool_result block
                    let tool_content = block.get("content").and_then(|c| {
                        // Content can be a string or an object with type "text"
                        if let Some(s) = c.as_str() {
                            Some(s.to_string())
                        } else if let Some(obj) = c.as_object() {
                            obj.get("text").and_then(|t| t.as_str()).map(String::from)
                        } else if let Some(arr) = c.as_array() {
                            // Handle array of content items in tool_result
                            let mut result = String::new();
                            for item in arr {
                                if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                                    result.push_str(text);
                                } else if let Some(text) = item.as_str() {
                                    result.push_str(text);
                                }
                            }
                            Some(result)
                        } else {
                            None
                        }
                    });

                    let tool_call_id = block
                        .get("tool_use_id")
                        .and_then(|id| id.as_str())
                        .map(String::from);

                    let is_error = block
                        .get("is_error")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false);

                    messages.push(OpenAIMessage {
                        role: "tool".to_string(),
                        content: tool_content.map(serde_json::Value::String),
                        tool_call_id,
                        is_error: Some(is_error),
                        ..Default::default()
                    });
                }
            }
        }

        // Tool-result blocks are represented by the `role: "tool"` messages
        // emitted above. Keep only the remaining blocks so the original
        // tool_result payload is never duplicated into a phantom user turn,
        // and skip a tool-result-only user turn entirely.
        let mut content_source = msg.content.clone();
        if role == "user" {
            if let Some(arr) = msg.content.as_array() {
                let remaining: Vec<serde_json::Value> = arr
                    .iter()
                    .filter(|block| {
                        block.get("type").and_then(|t| t.as_str()) != Some("tool_result")
                    })
                    .cloned()
                    .collect();
                if remaining.len() != arr.len() {
                    if remaining.is_empty() {
                        continue;
                    }
                    content_source = serde_json::Value::Array(remaining);
                }
            }
        }
        let mut tool_calls: Option<Vec<OpenAIToolCall>> = None;
        let mut reasoning_content: Option<String> = None;
        let mut reasoning_blocks: Option<Vec<serde_json::Value>> = None;

        // Convert Anthropic assistant tool_use blocks into OpenAI tool_calls.
        // Keep non-tool content blocks as assistant content.
        if role == "assistant" {
            if let Some(arr) = msg.content.as_array() {
                let mut filtered_blocks: Vec<serde_json::Value> = Vec::new();
                let mut converted_tool_calls: Vec<OpenAIToolCall> = Vec::new();
                let mut reasoning_parts: Vec<String> = Vec::new();
                let mut signed_reasoning_blocks: Vec<serde_json::Value> = Vec::new();

                for block in arr {
                    match block.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                        "tool_use" => {
                            let id = block
                                .get("id")
                                .and_then(|v| v.as_str())
                                .filter(|v| !v.is_empty())
                                .unwrap_or("toolu_unknown")
                                .to_string();
                            let name = block
                                .get("name")
                                .and_then(|v| v.as_str())
                                .filter(|v| !v.is_empty())
                                .unwrap_or("tool")
                                .to_string();
                            let arguments = block
                                .get("input")
                                .cloned()
                                .unwrap_or_else(|| serde_json::json!({}))
                                .to_string();

                            converted_tool_calls.push(OpenAIToolCall {
                                id: Some(id),
                                tool_type: Some("function".to_string()),
                                function: Some(OpenAIToolFunction { name, arguments }),
                                extra_content: None,
                            });
                        }
                        "thinking" => {
                            if let Some(thinking) = block.get("thinking").and_then(|t| t.as_str()) {
                                if !thinking.is_empty() {
                                    reasoning_parts.push(thinking.to_string());
                                    let mut reasoning_block =
                                        serde_json::json!({"thinking": thinking});
                                    if let Some(signature) = block
                                        .get("signature")
                                        .and_then(|t| t.as_str())
                                        .filter(|signature| !signature.is_empty())
                                    {
                                        reasoning_block["signature"] =
                                            serde_json::Value::String(signature.to_string());
                                    }
                                    signed_reasoning_blocks.push(reasoning_block);
                                }
                            }
                        }
                        "redacted_thinking" => {
                            // Opaque encrypted reasoning payload cannot be rendered as readable
                            // text on OpenAI surfaces; drop it rather than stringifying JSON.
                        }
                        _ => filtered_blocks.push(block.clone()),
                    }
                }

                content_source = serde_json::Value::Array(filtered_blocks);
                if !converted_tool_calls.is_empty() {
                    tool_calls = Some(converted_tool_calls);
                }
                if !reasoning_parts.is_empty() {
                    reasoning_content = Some(reasoning_parts.join("\n\n"));
                }
                if !signed_reasoning_blocks.is_empty() {
                    reasoning_blocks = Some(signed_reasoning_blocks);
                }
            }

            // DeepSeek reasoning models require `reasoning_content` to be present
            // on assistant turns that participate in tool calling.
            if is_reasoning_model && reasoning_content.is_none() {
                reasoning_content = Some(String::new());
            }
        }

        // Handle regular message content
        let content = normalize_message_content(&content_source);

        if has_nonempty_content(&content) || role != "user" {
            messages.push(OpenAIMessage {
                role: role.to_string(),
                content: Some(content),
                reasoning_content,
                reasoning_blocks,
                tool_call_id: msg.tool_call_id.clone(),
                is_error: None,
                tool_calls,
            });
        }
    }

    OpenAIRequest {
        model: model.to_string(),
        messages,
        // Use max_completion_tokens for reasoning models to allow for reasoning
        max_tokens: if is_reasoning_model {
            None
        } else {
            anthropic_req.max_tokens
        },
        max_completion_tokens: if is_reasoning_model {
            anthropic_req.max_tokens
        } else {
            None
        },
        temperature: anthropic_req.temperature,
        stream: anthropic_req.stream,
        tools: convert_anthropic_tools_to_openai(&anthropic_req.tools),
        // Only effort is translated from output_config. Other members, including
        // format, are omitted: this path does not map structured-output schemas
        // to OpenAI response_format. See docs/configuration.md for routing limits.
        reasoning_effort: match anthropic_req
            .output_config
            .as_ref()
            .and_then(|output| output.get("effort"))
        {
            None | Some(serde_json::Value::Null) => is_reasoning_model.then(|| "high".to_string()),
            Some(serde_json::Value::String(effort)) => Some(effort.to_owned()),
            // A present non-string effort cannot be represented by OpenAI's
            // typed string field; emit nothing rather than substituting a
            // synthesized default.
            Some(_) => None,
        },
        thinking: if is_deepseek && !is_reasoning_model {
            Some(serde_json::json!({"type": "disabled"}))
        } else {
            None
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn anthropic_to_openai_preserves_signed_reasoning_blocks() {
        let request = AnthropicRequest {
            model: "MiniMax-M3.1-Flash".to_string(),
            messages: vec![Message {
                role: "assistant".to_string(),
                content: json!([
                    {"type": "thinking", "thinking": "Select the tool.", "signature": "sig-1"},
                    {"type": "tool_use", "id": "call_1", "name": "get_weather", "input": {}}
                ]),
                tool_call_id: None,
            }],
            system: None,
            max_tokens: Some(128),
            temperature: None,
            stream: Some(false),
            tools: None,
            thinking: None,
            output_config: None,
            extra: serde_json::Map::new(),
        };

        let converted = translate_request_anthropic_to_openai(&request, "MiniMax-M3.1-Flash");
        let message = &converted.messages[0];
        assert_eq!(
            message.reasoning_content.as_deref(),
            Some("Select the tool.")
        );
        let blocks = message.reasoning_blocks.as_ref().unwrap();
        assert_eq!(blocks[0]["thinking"], "Select the tool.");
        assert_eq!(blocks[0]["signature"], "sig-1");
        assert_eq!(
            message.tool_calls.as_ref().unwrap()[0].id.as_deref(),
            Some("call_1")
        );
        assert!(message.content.as_ref().is_none_or(|content| {
            content.as_array().is_some_and(|blocks| blocks.is_empty())
                || content.as_str().is_some_and(str::is_empty)
        }));
    }

    #[test]
    fn openai_image_block_string_data_url_becomes_base64_source() {
        let block = json!({
            "type": "image_url",
            "image_url": "data:image/png;base64,AAAA"
        });
        let converted = openai_image_block_to_anthropic(&block).unwrap();
        assert_eq!(converted["type"], "image");
        assert_eq!(converted["source"]["type"], "base64");
        assert_eq!(converted["source"]["media_type"], "image/png");
        assert_eq!(converted["source"]["data"], "AAAA");
    }

    #[test]
    fn openai_image_block_object_url_becomes_url_source() {
        let block = json!({
            "type": "image_url",
            "image_url": {"url": "https://example.test/pic.png", "detail": "low"}
        });
        let converted = openai_image_block_to_anthropic(&block).unwrap();
        assert_eq!(converted["type"], "image");
        assert_eq!(converted["source"]["type"], "url");
        assert_eq!(converted["source"]["url"], "https://example.test/pic.png");
    }

    #[test]
    fn openai_image_block_normalizes_anthropic_media_types() {
        let with_params = json!({
            "type": "image_url",
            "image_url": "data:image/png;charset=utf-8;base64,AAAA"
        });
        let converted = openai_image_block_to_anthropic(&with_params).unwrap();
        assert_eq!(converted["source"]["media_type"], "image/png");

        let jpg_alias = json!({
            "type": "image_url",
            "image_url": {"url": "data:image/jpg;base64,AAAA"}
        });
        let converted = openai_image_block_to_anthropic(&jpg_alias).unwrap();
        assert_eq!(converted["source"]["media_type"], "image/jpeg");
    }

    #[test]
    fn openai_image_block_ignores_non_image_blocks() {
        assert!(openai_image_block_to_anthropic(&json!({"type": "text", "text": "hi"})).is_none());
        assert!(openai_image_block_to_anthropic(&json!({"type": "image_url"})).is_none());
    }

    #[test]
    fn normalize_message_content_preserves_openai_image_blocks() {
        let content = json!([
            {"type": "text", "text": "look:"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]);
        let converted = normalize_message_content(&content);
        let blocks = converted.as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1]["type"], "image_url");
        assert_eq!(blocks[1]["image_url"]["url"], "data:image/png;base64,AAAA");
    }

    #[test]
    fn anthropic_to_openai_drops_redacted_thinking_blocks() {
        let request = AnthropicRequest {
            model: "claude-sonnet-4-6".to_string(),
            messages: vec![
                Message {
                    role: "assistant".to_string(),
                    content: json!([
                        {"type": "redacted_thinking", "data": "secret-opaque-blob-1"},
                        {"type": "tool_use", "id": "call_1", "name": "get_weather", "input": {"city": "NYC"}}
                    ]),
                    tool_call_id: None,
                },
                Message {
                    role: "assistant".to_string(),
                    content: json!([
                        {"type": "redacted_thinking", "data": "secret-opaque-blob-2"},
                        {"type": "text", "text": "Visible answer"}
                    ]),
                    tool_call_id: None,
                },
            ],
            system: None,
            max_tokens: Some(128),
            temperature: None,
            stream: Some(false),
            tools: None,
            thinking: None,
            output_config: None,
            extra: serde_json::Map::new(),
        };

        let converted = translate_request_anthropic_to_openai(&request, "gpt-5");
        let serialized = serde_json::to_string(&converted).unwrap();
        assert!(!serialized.contains("redacted_thinking"));
        assert!(!serialized.contains("secret-opaque-blob-1"));
        assert!(!serialized.contains("secret-opaque-blob-2"));

        assert_eq!(
            converted.messages[0].tool_calls.as_ref().unwrap()[0]
                .id
                .as_deref(),
            Some("call_1")
        );
        assert_eq!(converted.messages[0].content, Some(json!("")));
        assert_eq!(converted.messages[1].content, Some(json!("Visible answer")));
    }

    #[test]
    fn tool_result_is_error_is_preserved_in_openai_tool_message() {
        let make_request = |is_error: bool| {
            serde_json::from_value::<AnthropicRequest>(json!({
                "model": "claude-3",
                "max_tokens": 1024,
                "messages": [
                    {
                        "role": "user",
                        "content": [
                            {
                                "type": "tool_result",
                                "tool_use_id": "c",
                                "content": "same",
                                "is_error": is_error
                            }
                        ]
                    }
                ]
            }))
            .expect("request parses")
        };

        let translated = translate_request_anthropic_to_openai(&make_request(true), "claude-3");
        let tool = translated
            .messages
            .iter()
            .find(|message| message.role == "tool")
            .expect("tool message emitted");
        assert_eq!(tool.tool_call_id.as_deref(), Some("c"));
        assert_eq!(tool.is_error, Some(true));
        assert!(
            !serde_json::to_value(&tool)
                .expect("message should serialize")
                .as_object()
                .expect("message should be an object")
                .contains_key("is_error"),
            "router-internal is_error must not leak into the wire body"
        );

        let translated = translate_request_anthropic_to_openai(&make_request(false), "claude-3");
        let tool = translated
            .messages
            .iter()
            .find(|message| message.role == "tool")
            .expect("tool message emitted");
        assert_eq!(tool.is_error, Some(false));
    }
}

#[cfg(test)]
mod string_image_url_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalize_message_content_wraps_string_image_url_into_object_form() {
        let content = json!([
            {"type": "text", "text": "see:"},
            {"type": "image_url", "image_url": "data:image/png;base64,AAAA"}
        ]);
        let converted = normalize_message_content(&content);
        let blocks = converted.as_array().unwrap();
        assert_eq!(blocks[1]["type"], "image_url");
        assert_eq!(blocks[1]["image_url"]["url"], "data:image/png;base64,AAAA");
    }
}
