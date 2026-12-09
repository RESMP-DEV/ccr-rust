// SPDX-License-Identifier: AGPL-3.0-or-later
//! Frontend implementation for OpenAI's Codex CLI API format.
//!
//! This frontend handles requests and responses that conform to the OpenAI
//! Chat Completions API specification, which is used by the Codex CLI.

use anyhow::Result;
use axum::http::HeaderMap;
use serde_json::Value;
use std::collections::VecDeque;

use tracing::debug;

use crate::frontend::{ContentBlock, Frontend, InternalRequest, InternalResponse, Message, Tool};

/// Frontend for the OpenAI Codex CLI client.
#[derive(Debug, Clone, Default)]
pub struct CodexFrontend;

impl CodexFrontend {
    /// Creates a new CodexFrontend instance.
    pub fn new() -> Self {
        Self
    }
}

fn normalize_codex_role(role: &str) -> &str {
    match role {
        // OpenAI Responses API uses `developer`; many OpenAI-compatible
        // backends only accept `system`.
        "developer" => "system",
        _ => role,
    }
}

fn convert_openai_tool_call_to_tool_use(tool_call: &Value) -> Option<Value> {
    let function = tool_call.get("function")?;
    let name = function.get("name")?.as_str()?;
    let arguments = function
        .get("arguments")
        .and_then(|v| v.as_str())
        .unwrap_or("{}");
    let input = match serde_json::from_str::<Value>(arguments) {
        Ok(value) if value.is_object() => value,
        _ if !arguments.is_empty() => serde_json::json!({ "input": arguments }),
        _ => serde_json::json!({}),
    };
    let id = tool_call
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .unwrap_or("toolu_unknown");

    Some(serde_json::json!({
        "type": "tool_use",
        "id": id,
        "name": name,
        "input": input
    }))
}

fn convert_assistant_content_with_tool_calls(
    content: Option<&Value>,
    tool_calls: &[Value],
) -> Value {
    let mut blocks: Vec<Value> = Vec::new();

    if let Some(content) = content {
        match content {
            Value::String(text) if !text.is_empty() => {
                blocks.push(serde_json::json!({
                    "type": "text",
                    "text": text
                }));
            }
            Value::String(_) => {}
            Value::Array(items) => {
                for item in items {
                    if let Some(part_type) = item.get("type").and_then(|v| v.as_str()) {
                        match part_type {
                            "text" => {
                                let text = item.get("text").and_then(|v| v.as_str());
                                if text.is_some_and(|text| !text.is_empty()) {
                                    blocks.push(serde_json::json!({
                                        "type": "text",
                                        "text": text.unwrap_or_default()
                                    }));
                                }
                            }
                            _ => blocks.push(item.clone()),
                        }
                    } else if let Some(text) = item.as_str() {
                        blocks.push(serde_json::json!({
                            "type": "text",
                            "text": text
                        }));
                    } else {
                        blocks.push(item.clone());
                    }
                }
            }
            Value::Null => {}
            other => {
                blocks.push(serde_json::json!({
                    "type": "text",
                    "text": other.to_string()
                }));
            }
        }
    }

    for tool_call in tool_calls {
        if let Some(tool_use) = convert_openai_tool_call_to_tool_use(tool_call) {
            blocks.push(tool_use);
        }
    }

    Value::Array(blocks)
}

fn reasoning_blocks_from_message(message: &Value) -> Vec<Value> {
    if let Some(blocks) = message.get("reasoning_blocks").and_then(Value::as_array) {
        return blocks
            .iter()
            .filter_map(|block| {
                let thinking = block.get("thinking")?.as_str()?;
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
            })
            .collect();
    }

    let Some(reasoning) = message
        .get("reasoning_content")
        .and_then(Value::as_str)
        .filter(|reasoning| !reasoning.is_empty())
    else {
        return Vec::new();
    };
    let mut block = serde_json::json!({
        "type": "thinking",
        "thinking": reasoning
    });
    if let Some(signature) = message
        .get("reasoning_signature")
        .and_then(Value::as_str)
        .filter(|signature| !signature.is_empty())
    {
        block["signature"] = Value::String(signature.to_string());
    }
    vec![block]
}

impl Frontend for CodexFrontend {
    /// Returns the name of the frontend.
    fn name(&self) -> &str {
        "codex"
    }

    /// Detects if the request is in OpenAI/Codex format.
    ///
    /// Detection criteria:
    /// - User-Agent header contains "codex"
    /// - Request body has OpenAI-style messages with "role" field
    fn detect(&self, headers: &HeaderMap, body: &Value) -> bool {
        // Check for codex User-Agent
        if let Some(user_agent) = headers.get("user-agent").and_then(|v| v.to_str().ok()) {
            if user_agent.to_ascii_lowercase().contains("codex") {
                return true;
            }
        }

        // Check for OpenAI format: messages with "role" field
        if let Some(messages) = body.get("messages").and_then(|m| m.as_array()) {
            // OpenAI format has messages with "role" (system/user/assistant)
            for message in messages {
                if message.get("role").is_some() {
                    return true;
                }
            }
        }

        false
    }

    /// Parses an incoming OpenAI request body into the internal normalized format.
    ///
    /// Converts OpenAI Chat Completions API format to InternalRequest.
    fn parse_request(&self, body: Value) -> Result<InternalRequest> {
        debug!("parsing Codex request");
        let model = body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("gpt-4")
            .to_string();

        // Parse messages
        let mut messages: Vec<Message> = Vec::new();
        let mut pending_tool_call_ids: VecDeque<String> = VecDeque::new();
        if let Some(msg_array) = body.get("messages").and_then(|m| m.as_array()) {
            for msg in msg_array {
                let role = msg
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or("user")
                    .to_string();
                let role = normalize_codex_role(&role).to_string();

                let assistant_tool_calls = if role == "assistant" {
                    msg.get("tool_calls").and_then(|v| v.as_array())
                } else {
                    None
                };

                // Handle content - can be string or array (for multimodal). For assistant
                // tool-calling turns, normalize OpenAI tool_calls into Anthropic tool_use blocks.
                let mut content = if let Some(tool_calls) = assistant_tool_calls {
                    for tool_call in tool_calls {
                        if let Some(id) = tool_call.get("id").and_then(|v| v.as_str()) {
                            if !id.is_empty() {
                                pending_tool_call_ids.push_back(id.to_string());
                            }
                        }
                    }
                    convert_assistant_content_with_tool_calls(msg.get("content"), tool_calls)
                } else {
                    msg.get("content").cloned().unwrap_or(Value::Null)
                };

                // Preserve signed/provider reasoning on assistant history. The
                // common `reasoning_content` shape is unsigned; `reasoning_blocks`
                // carries the ordered opaque signatures used for replay.
                let reasoning_blocks = reasoning_blocks_from_message(msg);
                if !reasoning_blocks.is_empty() {
                    match content {
                        Value::Array(blocks) => {
                            let mut ordered = reasoning_blocks;
                            ordered.extend(blocks);
                            content = Value::Array(ordered);
                        }
                        Value::String(text) => {
                            let mut blocks = reasoning_blocks;
                            if !text.is_empty() {
                                blocks.push(serde_json::json!({
                                    "type": "text",
                                    "text": text
                                }));
                            }
                            content = Value::Array(blocks);
                        }
                        Value::Null => content = Value::Array(reasoning_blocks),
                        other => {
                            let mut blocks = reasoning_blocks;
                            blocks.push(other);
                            content = Value::Array(blocks);
                        }
                    }
                }

                // Extract tool_call_id for tool messages
                let explicit_tool_call_id = msg
                    .get("tool_call_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let tool_call_id = if role == "tool" {
                    if let Some(call_id) = explicit_tool_call_id {
                        if let Some(index) =
                            pending_tool_call_ids.iter().position(|id| id == &call_id)
                        {
                            pending_tool_call_ids.remove(index);
                        }
                        Some(call_id)
                    } else if pending_tool_call_ids.len() == 1 {
                        pending_tool_call_ids.pop_front()
                    } else {
                        None
                    }
                } else {
                    explicit_tool_call_id
                };

                messages.push(Message {
                    role,
                    content,
                    tool_call_id,
                });
            }
        }

        // Extract optional fields
        let max_tokens = body
            .get("max_tokens")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .or_else(|| {
                body.get("max_completion_tokens")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32)
            });

        let temperature = body.get("temperature").and_then(|v| v.as_f64());

        let stream = body.get("stream").and_then(|v| v.as_bool());

        // Parse tools if present
        let tools = parse_openai_tools(&body)?;

        // Parse tool_choice if present
        let tool_choice = body.get("tool_choice").cloned();

        // Parse stop sequences if present (OpenAI accepts a string or an array of strings)
        let stop_sequences = body.get("stop").and_then(|v| match v {
            Value::String(s) => Some(vec![s.clone()]),
            Value::Array(arr) => Some(
                arr.iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        });

        // Collect extra params that are not standard
        let standard_keys: &[&str] = &[
            "model",
            "messages",
            "max_tokens",
            "max_completion_tokens",
            "temperature",
            "stream",
            "tools",
            "tool_choice",
            "stop",
        ];
        let mut extra = serde_json::Map::new();
        if let Some(obj) = body.as_object() {
            for (key, value) in obj {
                if !standard_keys.contains(&key.as_str()) {
                    extra.insert(key.clone(), value.clone());
                }
            }
        }
        let extra_params = if extra.is_empty() {
            None
        } else {
            Some(Value::Object(extra))
        };

        Ok(InternalRequest {
            model,
            messages,
            system: None, // OpenAI uses system message in messages array
            max_tokens,
            temperature,
            stream,
            tools,
            tool_choice,
            stop_sequences,
            extra_params,
        })
    }

    /// Serializes an internal response into OpenAI Chat Completions format.
    ///
    /// Converts InternalResponse to OpenAI JSON response format.
    fn serialize_response(&self, response: InternalResponse) -> Result<Vec<u8>> {
        debug!(response_id = %response.id, content_blocks = response.content.len(), "serializing Codex response");
        let mut content = String::new();
        let mut reasoning_content = String::new();
        let mut reasoning_blocks: Vec<Value> = Vec::new();
        let mut tool_calls: Vec<Value> = Vec::new();

        for block in &response.content {
            match block {
                ContentBlock::Text { text } => {
                    content.push_str(text);
                }
                ContentBlock::ToolUse { id, name, input } => {
                    // Convert to OpenAI tool_calls format
                    tool_calls.push(serde_json::json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": input.to_string()
                        }
                    }));
                }
                ContentBlock::ToolResult { .. } => {
                    // Tool results are typically in user messages, not assistant responses
                }
                ContentBlock::Image { source } => {
                    // OpenAI chat completions has no assistant-image output.
                    // Emit a text marker instead of silently dropping the
                    // block so clients can tell an image was produced. URL
                    // sources are never echoed back: they can embed data:
                    // payloads or query-string credentials.
                    let marker = match source {
                        crate::frontend::ImageSource::Base64 { media_type, .. } => {
                            format!("[image: {media_type}]")
                        }
                        crate::frontend::ImageSource::Url { .. } => "[image]".to_string(),
                    };
                    if !content.is_empty() {
                        content.push('\n');
                    }
                    content.push_str(&marker);
                }
                ContentBlock::Thinking {
                    thinking,
                    signature,
                } => {
                    // Accumulate thinking content separately for the reasoning_content field
                    if !reasoning_content.is_empty() {
                        reasoning_content.push('\n');
                    }
                    reasoning_content.push_str(thinking);
                    let mut reasoning_block = serde_json::json!({"thinking": thinking});
                    if let Some(signature) =
                        signature.as_ref().filter(|signature| !signature.is_empty())
                    {
                        reasoning_block["signature"] = Value::String(signature.clone());
                    }
                    reasoning_blocks.push(reasoning_block);
                }
            }
        }

        // Map stop_reason from internal to OpenAI format
        let finish_reason = response.stop_reason.as_deref().map(|reason| {
            match reason {
                "end_turn" => "stop",
                "max_tokens" => "length",
                "tool_use" => "tool_calls",
                "stop_sequence" => "stop",
                other => other,
            }
            .to_string()
        });

        // Build the message object
        let mut message = serde_json::json!({
            "role": response.role,
            "content": content
        });

        if !reasoning_content.is_empty() {
            message["reasoning_content"] = Value::String(reasoning_content);
        }
        if !reasoning_blocks.is_empty() {
            message["reasoning_blocks"] = Value::Array(reasoning_blocks);
        }

        // Also check for reasoning_content in extra_data (from non-Anthropic providers)
        // This takes precedence over locally accumulated reasoning_content
        if let Some(extra) = &response.extra_data {
            if let Some(obj) = extra.as_object() {
                if let Some(rc) = obj.get("reasoning_content").and_then(|v| v.as_str()) {
                    if !rc.is_empty() {
                        message["reasoning_content"] = Value::String(rc.to_string());
                    }
                }
                if let Some(refusal) = obj.get("refusal").and_then(|v| v.as_str()) {
                    if !refusal.is_empty() {
                        message["refusal"] = Value::String(refusal.to_string());
                    }
                }
            }
        }

        // Add tool_calls if present
        if !tool_calls.is_empty() {
            message["tool_calls"] = Value::Array(tool_calls);
        }

        // Build the OpenAI response
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let mut openai_response = serde_json::json!({
            "id": response.id,
            "object": "chat.completion",
            "created": now,
            "model": response.model,
            "choices": [{
                "index": 0,
                "message": message,
                "finish_reason": finish_reason.unwrap_or_else(|| "stop".to_string())
            }]
        });

        // Add usage if available
        if let Some(usage) = &response.usage {
            let mut openai_usage = serde_json::json!({
                "prompt_tokens": usage.input_tokens,
                "completion_tokens": usage.output_tokens,
                "total_tokens": usage.input_tokens + usage.output_tokens
            });
            if let Some(details) = &usage.input_tokens_details {
                openai_usage["prompt_tokens_details"] = details.clone();
            }
            if let Some(details) = &usage.output_tokens_details {
                openai_usage["completion_tokens_details"] = details.clone();
            }
            openai_response["usage"] = openai_usage;
        }

        // Add extra data if present
        if let Some(extra) = &response.extra_data {
            if let Some(obj) = extra.as_object() {
                for (key, value) in obj {
                    if openai_response.get(key).is_none() {
                        openai_response[key] = value.clone();
                    }
                }
            }
        }

        serde_json::to_vec(&openai_response).map_err(anyhow::Error::from)
    }
}

/// Parse OpenAI-style tools into internal Tool format.
///
/// OpenAI format:
/// ```json
/// {
///   "type": "function",
///   "function": {
///     "name": "tool_name",
///     "description": "...",
///     "parameters": { ... }
///   }
/// }
/// ```
fn parse_openai_tools(body: &Value) -> Result<Option<Vec<Tool>>> {
    let tools = match body.get("tools") {
        Some(Value::Array(tools_array)) => {
            let mut tools: Vec<Tool> = Vec::new();
            for tool_value in tools_array {
                let tool_type = tool_value
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("function");

                if tool_type == "custom" {
                    let name = match tool_value.get("name").and_then(|v| v.as_str()) {
                        Some(n) if !n.is_empty() => n.to_string(),
                        _ => continue,
                    };
                    let description = Some(
                        tool_value
                            .get("description")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("Invoke this custom tool by passing the raw tool text in the 'input' field.")
                            .to_string(),
                    );
                    let input_schema = Some(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "input": {
                                "type": "string",
                                "description": "Raw text input for the custom tool."
                            }
                        },
                        "required": ["input"]
                    }));
                    tools.push(Tool {
                        name,
                        description,
                        input_schema,
                    });
                    continue;
                }

                if tool_type != "function" {
                    continue; // Skip non-function tools for now
                }

                // Be tolerant: some clients send tool definitions without a nested
                // `function` wrapper. Treat the top-level object as function config.
                let function = tool_value.get("function").unwrap_or(tool_value);

                let name = match function.get("name").and_then(|v| v.as_str()) {
                    Some(n) if !n.is_empty() => n.to_string(),
                    _ => continue, // Skip malformed tool entries
                };

                let description = function
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                let input_schema = function.get("parameters").cloned();

                tools.push(Tool {
                    name,
                    description,
                    input_schema,
                });
            }
            if tools.is_empty() {
                None
            } else {
                Some(tools)
            }
        }
        _ => None,
    };

    Ok(tools)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    use serde_json::json;

    fn create_frontend() -> CodexFrontend {
        CodexFrontend::new()
    }

    #[test]
    fn test_name() {
        let frontend = create_frontend();
        assert_eq!(frontend.name(), "codex");
    }

    #[test]
    fn test_detect_codex_user_agent() {
        let frontend = create_frontend();
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", "codex-cli/1.0.0".parse().unwrap());

        let body = json!({});
        assert!(frontend.detect(&headers, &body));
    }

    #[test]
    fn test_detect_openai_format() {
        let frontend = create_frontend();
        let headers = HeaderMap::new();
        let body = json!({
            "messages": [
                {"role": "system", "content": "You are helpful"},
                {"role": "user", "content": "Hi"}
            ]
        });

        assert!(frontend.detect(&headers, &body));
    }

    #[test]
    fn test_detect_not_codex_format() {
        let frontend = create_frontend();
        let headers = HeaderMap::new();
        // Pure Anthropic format: has top-level model but messages without role field
        let body = json!({
            "model": "claude-sonnet-4-6",
            "messages": [{"content": "Hi"}]
        });

        // Anthropic format without role fields should not be detected as Codex
        assert!(!frontend.detect(&headers, &body));
    }

    #[test]
    fn test_parse_request_simple() {
        let frontend = create_frontend();
        let body = json!({
            "model": "gpt-4",
            "messages": [
                {"role": "system", "content": "You are helpful"},
                {"role": "user", "content": "Hello"}
            ],
            "max_tokens": 100,
            "temperature": 0.7
        });

        let request = frontend.parse_request(body).unwrap();

        assert_eq!(request.model, "gpt-4");
        assert_eq!(request.messages.len(), 2);
        assert_eq!(request.messages[0].role, "system");
        assert_eq!(request.messages[1].role, "user");
        assert_eq!(request.max_tokens, Some(100));
        assert_eq!(request.temperature, Some(0.7));
    }

    #[test]
    fn test_parse_request_normalizes_developer_role() {
        let frontend = create_frontend();
        let body = json!({
            "model": "gpt-4",
            "messages": [
                {"role": "developer", "content": "Policy"},
                {"role": "user", "content": "Hello"}
            ]
        });

        let request = frontend.parse_request(body).unwrap();
        assert_eq!(request.messages.len(), 2);
        assert_eq!(request.messages[0].role, "system");
        assert_eq!(request.messages[1].role, "user");
    }

    #[test]
    fn test_parse_request_with_tools() {
        let frontend = create_frontend();
        let body = json!({
            "model": "gpt-4",
            "messages": [{"role": "user", "content": "Calculate 2+2"}],
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "calculator",
                        "description": "Performs calculations",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "expression": {"type": "string"}
                            }
                        }
                    }
                }
            ]
        });

        let request = frontend.parse_request(body).unwrap();

        assert!(request.tools.is_some());
        let tools = request.tools.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "calculator");
        assert_eq!(
            tools[0].description,
            Some("Performs calculations".to_string())
        );
    }

    #[test]
    fn test_parse_request_with_tools_without_function_wrapper() {
        let frontend = create_frontend();
        let body = json!({
            "model": "gpt-4",
            "messages": [{"role": "user", "content": "Run tool"}],
            "tools": [
                {
                    "type": "function",
                    "name": "calculator",
                    "description": "Inline tool definition",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "expression": {"type": "string"}
                        }
                    }
                }
            ]
        });

        let request = frontend.parse_request(body).unwrap();
        let tools = request.tools.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "calculator");
    }

    #[test]
    fn test_parse_request_skips_malformed_tool_entries() {
        let frontend = create_frontend();
        let body = json!({
            "model": "gpt-4",
            "messages": [{"role": "user", "content": "Run tool"}],
            "tools": [
                {
                    "type": "function",
                    "description": "Missing name should be ignored"
                }
            ]
        });

        let request = frontend.parse_request(body).unwrap();
        assert!(request.tools.is_none());
    }

    #[test]
    fn test_parse_request_converts_assistant_tool_calls_to_tool_use_blocks() {
        let frontend = create_frontend();
        let body = json!({
            "model": "gpt-4",
            "messages": [
                {
                    "role": "assistant",
                    "content": "I will call a tool",
                    "tool_calls": [{
                        "id": "call_abc",
                        "type": "function",
                        "function": {
                            "name": "calculator",
                            "arguments": "{\"expression\":\"2+2\"}"
                        }
                    }]
                }
            ]
        });

        let request = frontend.parse_request(body).unwrap();
        assert_eq!(request.messages.len(), 1);
        let blocks = request.messages[0]
            .content
            .as_array()
            .expect("assistant content should be block array");
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "I will call a tool");
        assert_eq!(blocks[1]["type"], "tool_use");
        assert_eq!(blocks[1]["id"], "call_abc");
        assert_eq!(blocks[1]["name"], "calculator");
        assert_eq!(blocks[1]["input"], json!({"expression": "2+2"}));
    }

    #[test]
    fn test_parse_request_with_reasoning_content() {
        let frontend = create_frontend();
        let body = json!({
            "model": "gpt-4",
            "messages": [
                {
                    "role": "assistant",
                    "content": "Final answer.",
                    "reasoning_content": "Let me think..."
                }
            ]
        });

        let request = frontend.parse_request(body).unwrap();
        assert_eq!(request.messages.len(), 1);
        let blocks = request.messages[0]
            .content
            .as_array()
            .expect("content should be block array");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["thinking"], "Let me think...");
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[1]["text"], "Final answer.");
    }

    #[test]
    fn test_parse_request_preserves_signed_reasoning_blocks_before_tool_use() {
        let frontend = create_frontend();
        let body = json!({
            "model": "gpt-4",
            "messages": [
                {
                    "role": "assistant",
                    "content": "",
                    "reasoning_blocks": [
                        {"thinking": "Select the tool.", "signature": "sig-1"}
                    ],
                    "tool_calls": [{
                        "id": "call_abc",
                        "type": "function",
                        "function": {
                            "name": "calculator",
                            "arguments": "{\"expression\":\"2+2\"}"
                        }
                    }]
                }
            ]
        });

        let request = frontend.parse_request(body).unwrap();
        let blocks = request.messages[0]
            .content
            .as_array()
            .expect("assistant content should be block array");
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["thinking"], "Select the tool.");
        assert_eq!(blocks[0]["signature"], "sig-1");
        assert_eq!(blocks[1]["type"], "tool_use");
        assert_eq!(blocks[1]["id"], "call_abc");
    }

    #[test]
    fn test_parse_request_infers_tool_call_id_when_unambiguous() {
        let frontend = create_frontend();
        let body = json!({
            "model": "gpt-4",
            "messages": [
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_abc",
                        "type": "function",
                        "function": {
                            "name": "calculator",
                            "arguments": "{\"expression\":\"2+2\"}"
                        }
                    }]
                },
                {
                    "role": "tool",
                    "content": "4"
                }
            ]
        });

        let request = frontend.parse_request(body).unwrap();
        assert_eq!(request.messages.len(), 2);
        assert_eq!(request.messages[1].role, "tool");
        assert_eq!(
            request.messages[1].tool_call_id.as_deref(),
            Some("call_abc")
        );
    }

    #[test]
    fn test_parse_request_does_not_infer_tool_call_id_when_ambiguous() {
        let frontend = create_frontend();
        let body = json!({
            "model": "gpt-4",
            "messages": [
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_a",
                        "type": "function",
                        "function": {
                            "name": "first",
                            "arguments": "{}"
                        }
                    }, {
                        "id": "call_b",
                        "type": "function",
                        "function": {
                            "name": "second",
                            "arguments": "{}"
                        }
                    }]
                },
                {
                    "role": "tool",
                    "content": "result"
                }
            ]
        });

        let request = frontend.parse_request(body).unwrap();
        assert_eq!(request.messages.len(), 2);
        assert!(request.messages[1].tool_call_id.is_none());
    }

    #[test]
    fn test_serialize_response_simple() {
        let frontend = create_frontend();
        let response = InternalResponse {
            id: "chatcmpl-123".to_string(),
            response_type: "message".to_string(),
            role: "assistant".to_string(),
            model: "gpt-4".to_string(),
            content: vec![ContentBlock::Text {
                text: "Hello, world!".to_string(),
            }],
            stop_reason: Some("end_turn".to_string()),
            usage: Some(crate::frontend::Usage {
                input_tokens: 10,
                output_tokens: 5,
                input_tokens_details: None,
                output_tokens_details: None,
            }),
            extra_data: None,
        };

        let bytes = frontend.serialize_response(response).unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(json["id"], "chatcmpl-123");
        assert_eq!(json["object"], "chat.completion");
        assert_eq!(json["model"], "gpt-4");
        assert_eq!(json["choices"][0]["message"]["content"], "Hello, world!");
        assert!(json["choices"][0]["message"]
            .get("reasoning_content")
            .is_none());
        assert_eq!(json["choices"][0]["finish_reason"], "stop");
        assert_eq!(json["usage"]["prompt_tokens"], 10);
        assert_eq!(json["usage"]["completion_tokens"], 5);
    }

    #[test]
    fn test_serialize_response_with_tool_calls() {
        let frontend = create_frontend();
        let response = InternalResponse {
            id: "chatcmpl-456".to_string(),
            response_type: "message".to_string(),
            role: "assistant".to_string(),
            model: "gpt-4".to_string(),
            content: vec![
                ContentBlock::Text {
                    text: "I'll calculate that.".to_string(),
                },
                ContentBlock::ToolUse {
                    id: "call_abc123".to_string(),
                    name: "calculator".to_string(),
                    input: json!({"expression": "2+2"}),
                },
            ],
            stop_reason: Some("tool_use".to_string()),
            usage: None,
            extra_data: None,
        };

        let bytes = frontend.serialize_response(response).unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(json["choices"][0]["finish_reason"], "tool_calls");
        assert!(json["choices"][0]["message"]["tool_calls"].is_array());
        assert_eq!(
            json["choices"][0]["message"]["tool_calls"][0]["type"],
            "function"
        );
        assert_eq!(
            json["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "calculator"
        );
    }

    #[test]
    fn test_serialize_response_with_reasoning_content() {
        // Test that reasoning_content is preserved in the response
        let frontend = create_frontend();
        let response = InternalResponse {
            id: "chatcmpl-999".to_string(),
            response_type: "message".to_string(),
            role: "assistant".to_string(),
            model: "gpt-4".to_string(),
            content: vec![
                ContentBlock::Thinking {
                    thinking: "Let me think...".to_string(),
                    signature: None,
                },
                ContentBlock::Thinking {
                    thinking: "Need one more step.".to_string(),
                    signature: None,
                },
                ContentBlock::Text {
                    text: "Final answer.".to_string(),
                },
            ],
            stop_reason: Some("end_turn".to_string()),
            usage: None,
            extra_data: None,
        };

        let bytes = frontend.serialize_response(response).unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();

        let content = json["choices"][0]["message"]["content"].as_str().unwrap();
        assert_eq!(content, "Final answer.");
        assert!(!content.contains("<thinking>"));

        assert_eq!(
            json["choices"][0]["message"]["reasoning_content"],
            "Let me think...\nNeed one more step."
        );
    }

    #[test]
    fn test_serialize_response_preserves_signed_reasoning_blocks() {
        let frontend = create_frontend();
        let response = InternalResponse {
            id: "chatcmpl-signed".to_string(),
            response_type: "message".to_string(),
            role: "assistant".to_string(),
            model: "MiniMax-M3.1-Flash".to_string(),
            content: vec![
                ContentBlock::Thinking {
                    thinking: "Select the tool.".to_string(),
                    signature: Some("sig-1".to_string()),
                },
                ContentBlock::ToolUse {
                    id: "call_abc".to_string(),
                    name: "calculator".to_string(),
                    input: json!({"expression": "2+2"}),
                },
            ],
            stop_reason: Some("tool_use".to_string()),
            usage: None,
            extra_data: None,
        };

        let bytes = frontend.serialize_response(response).unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        let message = &json["choices"][0]["message"];
        assert_eq!(
            message["reasoning_blocks"][0]["thinking"],
            "Select the tool."
        );
        assert_eq!(message["reasoning_blocks"][0]["signature"], "sig-1");
        assert_eq!(message["tool_calls"][0]["id"], "call_abc");
    }

    #[test]
    fn test_serialize_response_max_tokens() {
        let frontend = create_frontend();
        let response = InternalResponse {
            id: "chatcmpl-789".to_string(),
            response_type: "message".to_string(),
            role: "assistant".to_string(),
            model: "gpt-4".to_string(),
            content: vec![ContentBlock::Text {
                text: "This was cut off...".to_string(),
            }],
            stop_reason: Some("max_tokens".to_string()),
            usage: None,
            extra_data: None,
        };

        let bytes = frontend.serialize_response(response).unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(json["choices"][0]["finish_reason"], "length");
    }

    #[test]
    fn test_serialize_response_image_emits_marker() {
        let frontend = create_frontend();
        let response = InternalResponse {
            id: "chatcmpl-img".to_string(),
            response_type: "message".to_string(),
            role: "assistant".to_string(),
            model: "gpt-4".to_string(),
            content: vec![
                ContentBlock::Text {
                    text: "Here you go:".to_string(),
                },
                ContentBlock::Image {
                    source: crate::frontend::ImageSource::Base64 {
                        media_type: "image/png".to_string(),
                        data: "AAAA".to_string(),
                    },
                },
            ],
            stop_reason: Some("end_turn".to_string()),
            usage: None,
            extra_data: None,
        };

        let bytes = frontend.serialize_response(response).unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();

        let content = json["choices"][0]["message"]["content"].as_str().unwrap();
        assert_eq!(content, "Here you go:\n[image: image/png]");
    }

    #[test]
    fn test_parse_request_preserves_extra_openai_params_and_string_stop() {
        let frontend = create_frontend();
        let body = json!({
            "model": "gpt-4",
            "messages": [{"role": "user", "content": "Hello"}],
            "stop": "END",
            "top_p": 0.9,
            "n": 2,
            "presence_penalty": 0.1,
            "frequency_penalty": 0.2,
            "logit_bias": {"123": 1},
            "user": "user-42",
            "response_format": {"type": "json_object"},
            "seed": 1337
        });

        let request = frontend.parse_request(body).unwrap();
        assert_eq!(request.stop_sequences, Some(vec!["END".to_string()]));

        let extra = request
            .extra_params
            .expect("extra_params should preserve OpenAI sampling/format fields");
        assert_eq!(extra["top_p"], json!(0.9));
        assert_eq!(extra["n"], json!(2));
        assert_eq!(extra["presence_penalty"], json!(0.1));
        assert_eq!(extra["frequency_penalty"], json!(0.2));
        assert_eq!(extra["logit_bias"], json!({"123": 1}));
        assert_eq!(extra["user"], "user-42");
        assert_eq!(extra["response_format"], json!({"type": "json_object"}));
        assert_eq!(extra["seed"], json!(1337));
    }

    #[test]
    fn test_parse_request_preserves_array_stop() {
        let frontend = create_frontend();
        let body = json!({
            "model": "gpt-4",
            "messages": [{"role": "user", "content": "Hello"}],
            "stop": ["END", "STOP"]
        });

        let request = frontend.parse_request(body).unwrap();
        assert_eq!(
            request.stop_sequences,
            Some(vec!["END".to_string(), "STOP".to_string()])
        );
    }

    #[test]
    fn test_parse_request_parses_custom_tools() {
        let frontend = create_frontend();
        let body = json!({
            "model": "gpt-5.4",
            "messages": [{"role": "user", "content": "Patch file"}],
            "tools": [
                {
                    "type": "custom",
                    "name": "apply_patch",
                    "format": {"type": "grammar"}
                },
                {
                    "type": "custom",
                    "name": "sql_runner",
                    "description": "Execute raw SQL."
                },
                {
                    "type": "custom",
                    "description": "Missing name should be ignored"
                }
            ]
        });

        let request = frontend.parse_request(body).unwrap();
        let tools = request.tools.expect("custom tools should be parsed");
        assert_eq!(tools.len(), 2);

        let expected_schema = json!({
            "type": "object",
            "properties": {
                "input": {
                    "type": "string",
                    "description": "Raw text input for the custom tool."
                }
            },
            "required": ["input"]
        });

        assert_eq!(tools[0].name, "apply_patch");
        assert_eq!(
            tools[0].description.as_deref(),
            Some("Invoke this custom tool by passing the raw tool text in the 'input' field.")
        );
        assert_eq!(tools[0].input_schema.as_ref(), Some(&expected_schema));

        assert_eq!(tools[1].name, "sql_runner");
        assert_eq!(tools[1].description.as_deref(), Some("Execute raw SQL."));
        assert_eq!(tools[1].input_schema.as_ref(), Some(&expected_schema));
    }

    #[test]
    fn test_parse_request_preserves_raw_apply_patch_arguments() {
        let frontend = create_frontend();
        let raw_patch = "*** Begin Patch\n*** Update File: foo.rs\n@@\n-a\n+b\n*** End Patch";
        let body = json!({
            "model": "gpt-5.4",
            "messages": [
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        {
                            "id": "call_patch",
                            "type": "function",
                            "function": {
                                "name": "apply_patch",
                                "arguments": raw_patch
                            }
                        },
                        {
                            "id": "call_empty",
                            "type": "function",
                            "function": {
                                "name": "noop",
                                "arguments": ""
                            }
                        }
                    ]
                }
            ]
        });

        let request = frontend.parse_request(body).unwrap();
        let blocks = request.messages[0]
            .content
            .as_array()
            .expect("assistant content should be block array");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "tool_use");
        assert_eq!(blocks[0]["id"], "call_patch");
        assert_eq!(blocks[0]["name"], "apply_patch");
        assert_eq!(blocks[0]["input"], json!({"input": raw_patch}));

        assert_eq!(blocks[1]["type"], "tool_use");
        assert_eq!(blocks[1]["id"], "call_empty");
        assert_eq!(blocks[1]["name"], "noop");
        assert_eq!(blocks[1]["input"], json!({}));
    }
}
