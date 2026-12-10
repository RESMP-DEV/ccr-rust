use super::TryRequestError;
use crate::config::{Provider, ProviderProtocol};
use crate::router::ThoughtSignatureCache;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use tracing::trace;

pub(super) const GEMINI_THOUGHT_SIG_BYPASS: &str = "skip_thought_signature_validator";
const CUSTOM_TOOL_DEFAULT_DESCRIPTION: &str =
    "Invoke this custom tool by passing the raw tool text in the 'input' field.";

pub(in crate::router) fn is_gemini_openai_endpoint(provider: &Provider) -> bool {
    provider
        .api_base_url
        .to_ascii_lowercase()
        .contains("generativelanguage.googleapis.com")
}

/// Normalize one Responses-API or Chat-Completions tool definition into zero or
/// more standard OpenAI Chat Completions `{"type": "function", "function": ...}`
/// entries. Responses `custom` tools are mapped to a `{input: string}` function
/// schema and their names are recorded in `custom_tool_names`; other non-function
/// Responses-only tools (`web_search`, etc.) are omitted because strict Chat
/// Completions upstreams such as Gemini reject them.
fn normalize_chat_tool(
    tool: &Value,
    out: &mut Vec<Value>,
    custom_tool_names: &mut HashSet<String>,
) {
    let Some(obj) = tool.as_object() else {
        return;
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("function") => {
            if obj.get("function").is_some_and(Value::is_object) {
                out.push(tool.clone());
                return;
            }
            let Some(name) = obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
            else {
                return;
            };
            let mut function = Map::new();
            function.insert("name".to_string(), Value::String(name.to_string()));
            if let Some(desc) = obj.get("description").filter(|v| !v.is_null()) {
                function.insert("description".to_string(), desc.clone());
            }
            let parameters = obj
                .get("parameters")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            function.insert("parameters".to_string(), parameters);
            if let Some(strict) = obj.get("strict").filter(|v| !v.is_null()) {
                function.insert("strict".to_string(), strict.clone());
            }
            out.push(json!({
                "type": "function",
                "function": Value::Object(function),
            }));
        }
        Some("custom") => {
            let Some(name) = obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
            else {
                return;
            };
            custom_tool_names.insert(name.to_string());
            let description = obj
                .get("description")
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
                .unwrap_or(CUSTOM_TOOL_DEFAULT_DESCRIPTION);
            out.push(json!({
                "type": "function",
                "function": {
                    "name": name,
                    "description": description,
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "input": {
                                "type": "string",
                                "description": "Raw text input for the custom tool."
                            }
                        },
                        "required": ["input"]
                    }
                }
            }));
        }
        Some("namespace") => {
            if let Some(nested) = obj.get("tools").and_then(Value::as_array) {
                for entry in nested {
                    normalize_chat_tool(entry, out, custom_tool_names);
                }
            }
        }
        _ => {}
    }
}

/// Normalize Responses-API request fields (`tools`, `tool_choice`,
/// `previous_response_id`) onto standard OpenAI Chat Completions shape before
/// dispatching to `ProviderProtocol::Openai`.
fn normalize_openai_chat_request(
    provider: &Provider,
    object: &mut Map<String, Value>,
    thought_signatures: Option<&ThoughtSignatureCache>,
) {
    object.remove("previous_response_id");

    let mut has_tools = false;
    let mut custom_tool_names = HashSet::new();
    if let Some(tools_val) = object.remove("tools") {
        if let Some(tools) = tools_val.as_array() {
            let mut normalized = Vec::with_capacity(tools.len());
            for tool in tools {
                normalize_chat_tool(tool, &mut normalized, &mut custom_tool_names);
            }
            if !normalized.is_empty() {
                has_tools = true;
                object.insert("tools".to_string(), Value::Array(normalized));
            }
        }
    }

    if let Some(choice) = object.remove("tool_choice") {
        let normalized_choice = match choice {
            Value::String(ref s) if !has_tools && s == "required" => None,
            Value::String(_) => Some(choice),
            Value::Object(ref obj) => {
                if !has_tools {
                    None
                } else {
                    match obj.get("type").and_then(Value::as_str) {
                        Some("function") => {
                            if obj.get("function").is_some_and(Value::is_object) {
                                Some(choice)
                            } else {
                                obj.get("name")
                                    .and_then(Value::as_str)
                                    .filter(|n| !n.is_empty())
                                    .map(|name| {
                                        json!({
                                            "type": "function",
                                            "function": { "name": name }
                                        })
                                    })
                            }
                        }
                        Some("custom") => obj
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|n| !n.is_empty())
                            .map(|name| {
                                json!({
                                    "type": "function",
                                    "function": { "name": name }
                                })
                            }),
                        _ => None,
                    }
                }
            }
            _ => None,
        };
        if let Some(choice) = normalized_choice {
            object.insert("tool_choice".to_string(), choice);
        }
    }

    if !custom_tool_names.is_empty() {
        if let Some(messages) = object.get_mut("messages").and_then(Value::as_array_mut) {
            for message in messages {
                let Some(tool_calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut)
                else {
                    continue;
                };
                for tool_call in tool_calls {
                    let Some(func) = tool_call.get_mut("function").and_then(Value::as_object_mut)
                    else {
                        continue;
                    };
                    let is_custom = func
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| custom_tool_names.contains(name));
                    if !is_custom {
                        continue;
                    }
                    if let Some(raw_args) = func.get("arguments").and_then(Value::as_str) {
                        let already_wrapped =
                            serde_json::from_str::<Value>(raw_args).is_ok_and(|parsed| {
                                parsed
                                    .as_object()
                                    .and_then(|o| o.get("input"))
                                    .and_then(Value::as_str)
                                    .is_some()
                            });
                        if !already_wrapped {
                            func.insert(
                                "arguments".to_string(),
                                Value::String(json!({ "input": raw_args }).to_string()),
                            );
                        }
                    }
                }
            }
        }
    }

    if is_gemini_openai_endpoint(provider) {
        normalize_gemini_openai_request(object, thought_signatures);
    }
}

/// Apply Gemini OpenAI-compatibility requirements:
/// - strip unsupported `"thinking"` field copied from Anthropic payloads;
/// - map unsupported `reasoning_effort: "max"` to `"xhigh"`;
/// - replay cached authentic `extra_content.google.thought_signature` values
///   when available, falling back to Google's documented bypass sentinel only
///   for cross-provider `tool_calls` that lack a cached or incoming signature;
/// - wrap non-JSON-object `function.arguments` strings (such as Codex
///   `apply_patch` custom tool inputs) in `{"input": ...}`.
fn normalize_gemini_openai_request(
    object: &mut Map<String, Value>,
    thought_signatures: Option<&ThoughtSignatureCache>,
) {
    object.remove("thinking");
    if object
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .is_some_and(|effort| effort.eq_ignore_ascii_case("max"))
    {
        object.insert(
            "reasoning_effort".to_string(),
            Value::String("xhigh".to_string()),
        );
    }

    let Some(messages) = object.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for message in &mut *messages {
        let Some(tool_calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) else {
            continue;
        };
        for tool_call in tool_calls {
            let Some(tc_obj) = tool_call.as_object_mut() else {
                continue;
            };
            let has_sig = tc_obj
                .get("extra_content")
                .and_then(|ec| ec.get("google"))
                .and_then(|g| g.get("thought_signature"))
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            if !has_sig {
                let cached_sig = tc_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| thought_signatures.and_then(|c| c.get(id)));
                let sig = cached_sig.as_deref().unwrap_or(GEMINI_THOUGHT_SIG_BYPASS);
                let extra = tc_obj
                    .entry("extra_content".to_string())
                    .or_insert_with(|| json!({}));
                if !extra.is_object() {
                    *extra = json!({});
                }
                let google = extra
                    .as_object_mut()
                    .expect("checked object")
                    .entry("google".to_string())
                    .or_insert_with(|| json!({}));
                if !google.is_object() {
                    *google = json!({});
                }
                google.as_object_mut().expect("checked object").insert(
                    "thought_signature".to_string(),
                    Value::String(sig.to_string()),
                );
            }

            if let Some(func) = tc_obj.get_mut("function").and_then(Value::as_object_mut) {
                if let Some(raw_args) = func.get("arguments").and_then(Value::as_str) {
                    let is_json_object = serde_json::from_str::<Value>(raw_args)
                        .is_ok_and(|parsed| parsed.is_object());
                    if !is_json_object {
                        func.insert(
                            "arguments".to_string(),
                            Value::String(json!({ "input": raw_args }).to_string()),
                        );
                    }
                }
            }
        }
    }

    // Gemini OpenAI-compat rejects conversations ending in a model/assistant turn
    // ("Requests ending with a model turn are not supported.").
    while messages.len() >= 2
        && messages.last().is_some_and(is_empty_assistant_message)
        && messages[messages.len() - 2]
            .get("role")
            .and_then(Value::as_str)
            != Some("system")
    {
        messages.pop();
    }
    if messages.last().is_some_and(|message| {
        message.get("role").and_then(Value::as_str) == Some("assistant")
            && !message
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| !calls.is_empty())
    }) {
        messages.push(json!({
            "role": "user",
            "content": "Continue."
        }));
    }
}

fn is_empty_assistant_message(message: &Value) -> bool {
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return false;
    }
    if message
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty())
    {
        return false;
    }
    match message.get("content") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Array(items)) => items.is_empty(),
        Some(_) => false,
    }
}

/// Apply validated provider-level request requirements immediately before dispatch.
pub(in crate::router) fn apply_provider_request_overrides(
    provider: &Provider,
    request: &mut Value,
    thought_signatures: Option<&ThoughtSignatureCache>,
) -> Result<(), TryRequestError> {
    if provider.protocol == ProviderProtocol::Openai {
        if let Some(object) = request.as_object_mut() {
            normalize_openai_chat_request(provider, object, thought_signatures);
        }
    }
    if provider.force_adaptive_thinking {
        let object = request.as_object_mut().ok_or_else(|| {
            TryRequestError::Other(anyhow::anyhow!(
                "provider '{}' request override requires a JSON object",
                provider.name
            ))
        })?;
        object.insert("thinking".to_string(), json!({"type": "adaptive"}));
    }
    let Some(reasoning_effort) = provider.force_reasoning_effort.as_deref() else {
        return Ok(());
    };
    if provider.protocol != ProviderProtocol::Openai {
        return Err(TryRequestError::Other(anyhow::anyhow!(
            "provider '{}' force_reasoning_effort requires protocol 'openai'",
            provider.name
        )));
    }
    let object = request.as_object_mut().ok_or_else(|| {
        TryRequestError::Other(anyhow::anyhow!(
            "provider '{}' request override requires a JSON object",
            provider.name
        ))
    })?;
    object.insert(
        "reasoning_effort".to_string(),
        Value::String(reasoning_effort.to_string()),
    );
    trace!(
        provider = %provider.name,
        reasoning_effort,
        "forced provider reasoning effort"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(url: &str, protocol: ProviderProtocol) -> Provider {
        serde_json::from_value(json!({
            "name": "gemini-api",
            "api_base_url": url,
            "api_key": "test",
            "protocol": protocol,
            "models": ["gemini-4-hydrogen"]
        }))
        .expect("valid provider")
    }

    #[test]
    fn normalizes_codex_responses_tools_and_gemini_compat_fields() {
        let p = provider(
            "https://generativelanguage.googleapis.com/v1beta/openai",
            ProviderProtocol::Openai,
        );
        let mut req = json!({
            "model": "gemini-4-hydrogen",
            "reasoning_effort": "max",
            "previous_response_id": "resp_123",
            "messages": [
                {"role": "user", "content": "hi"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        {
                            "id": "call_1",
                            "type": "function",
                            "function": {"name": "exec_command", "arguments": "{\"cmd\":\"pwd\"}"}
                        },
                        {
                            "id": "call_2",
                            "type": "function",
                            "function": {"name": "apply_patch", "arguments": "*** Begin Patch\n*** End Patch"}
                        }
                    ]
                }
            ],
            "tools": [
                {
                    "type": "function",
                    "name": "exec_command",
                    "description": "Run shell",
                    "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}},
                    "strict": false
                },
                {
                    "type": "custom",
                    "name": "apply_patch",
                    "format": {"type": "grammar"}
                },
                {
                    "type": "namespace",
                    "name": "mcp",
                    "tools": [
                        {"type": "function", "name": "lookup", "description": "Find"}
                    ]
                },
                {
                    "type": "web_search",
                    "external_web_access": true
                }
            ],
            "tool_choice": {"type": "function", "name": "exec_command"}
        });

        apply_provider_request_overrides(&p, &mut req, None).unwrap();

        assert!(req.get("previous_response_id").is_none());
        assert_eq!(req["reasoning_effort"], "xhigh");
        assert_eq!(
            req["tools"],
            json!([
                {
                    "type": "function",
                    "function": {
                        "name": "exec_command",
                        "description": "Run shell",
                        "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}},
                        "strict": false
                    }
                },
                {
                    "type": "function",
                    "function": {
                        "name": "apply_patch",
                        "description": CUSTOM_TOOL_DEFAULT_DESCRIPTION,
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "input": {
                                    "type": "string",
                                    "description": "Raw text input for the custom tool."
                                }
                            },
                            "required": ["input"]
                        }
                    }
                },
                {
                    "type": "function",
                    "function": {
                        "name": "lookup",
                        "description": "Find",
                        "parameters": {"type": "object", "properties": {}}
                    }
                }
            ])
        );
        assert_eq!(
            req["tool_choice"],
            json!({"type": "function", "function": {"name": "exec_command"}})
        );
        let calls = req["messages"][1]["tool_calls"].as_array().unwrap();
        assert_eq!(
            calls[0]["extra_content"]["google"]["thought_signature"],
            GEMINI_THOUGHT_SIG_BYPASS
        );
        assert_eq!(calls[0]["function"]["arguments"], "{\"cmd\":\"pwd\"}");
        assert_eq!(
            calls[1]["extra_content"]["google"]["thought_signature"],
            GEMINI_THOUGHT_SIG_BYPASS
        );
        let wrapped: Value =
            serde_json::from_str(calls[1]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(wrapped, json!({"input": "*** Begin Patch\n*** End Patch"}));
    }

    #[test]
    fn preserves_existing_thought_signature_and_skips_responses_protocol() {
        let responses_p = provider("https://api.z.ai/api/v1", ProviderProtocol::Responses);
        let mut resp_req = json!({
            "model": "glm-5.4",
            "previous_response_id": "resp_keep",
            "tools": [{"type": "function", "name": "exec_command"}]
        });
        apply_provider_request_overrides(&responses_p, &mut resp_req, None).unwrap();
        assert_eq!(resp_req["previous_response_id"], "resp_keep");
        assert_eq!(resp_req["tools"][0]["name"], "exec_command");

        let gemini_p = provider(
            "https://generativelanguage.googleapis.com/v1beta/openai",
            ProviderProtocol::Openai,
        );
        let mut req = json!({
            "model": "gemini-4-hydrogen",
            "messages": [{
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "exec_command", "arguments": "{}"},
                    "extra_content": {"google": {"thought_signature": "real_sig_abc"}}
                }]
            }],
            "tools": [{"type": "web_search", "external_web_access": true}],
            "tool_choice": {"type": "web_search"}
        });
        apply_provider_request_overrides(&gemini_p, &mut req, None).unwrap();
        assert!(req.get("tools").is_none());
        assert!(req.get("tool_choice").is_none());
        assert_eq!(
            req["messages"][0]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            "real_sig_abc"
        );
    }

    #[test]
    fn replays_cached_authentic_signature_and_falls_back_to_bypass_for_unknown_calls() {
        let gemini_p = provider(
            "https://generativelanguage.googleapis.com/v1beta/openai",
            ProviderProtocol::Openai,
        );
        let cache = ThoughtSignatureCache::new();
        cache.record("call_cached", "authentic_sig_123");
        cache.record("call_explicit", "cached_should_not_override");

        let mut req = json!({
            "model": "gemini-4-hydrogen",
            "messages": [{
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {
                        "id": "call_cached",
                        "type": "function",
                        "function": {"name": "a", "arguments": "{}"}
                    },
                    {
                        "id": "call_explicit",
                        "type": "function",
                        "function": {"name": "b", "arguments": "{}"},
                        "extra_content": {"google": {"thought_signature": "explicit_incoming_sig"}}
                    },
                    {
                        "id": "call_cross_provider",
                        "type": "function",
                        "function": {"name": "c", "arguments": "{}"}
                    }
                ]
            }]
        });

        apply_provider_request_overrides(&gemini_p, &mut req, Some(&cache)).unwrap();
        let calls = req["messages"][0]["tool_calls"].as_array().unwrap();
        assert_eq!(
            calls[0]["extra_content"]["google"]["thought_signature"],
            "authentic_sig_123"
        );
        assert_eq!(
            calls[1]["extra_content"]["google"]["thought_signature"],
            "explicit_incoming_sig"
        );
        assert_eq!(
            calls[2]["extra_content"]["google"]["thought_signature"],
            GEMINI_THOUGHT_SIG_BYPASS
        );
    }

    #[test]
    fn converts_custom_tool_and_custom_tool_choice_with_description_preserved() {
        let p = provider("https://api.openai.com/v1", ProviderProtocol::Openai);
        let mut req = json!({
            "model": "gpt-5.4",
            "messages": [{"role": "user", "content": "patch file"}],
            "tools": [
                {
                    "type": "custom",
                    "name": "apply_patch",
                    "description": "Apply a unified patch.",
                    "format": {"type": "grammar"}
                }
            ],
            "tool_choice": {"type": "custom", "name": "apply_patch"}
        });

        apply_provider_request_overrides(&p, &mut req, None).unwrap();

        assert_eq!(
            req["tools"],
            json!([{
                "type": "function",
                "function": {
                    "name": "apply_patch",
                    "description": "Apply a unified patch.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "input": {
                                "type": "string",
                                "description": "Raw text input for the custom tool."
                            }
                        },
                        "required": ["input"]
                    }
                }
            }])
        );
        assert_eq!(
            req["tool_choice"],
            json!({"type": "function", "function": {"name": "apply_patch"}})
        );
    }

    #[test]
    fn non_gemini_openai_wraps_custom_tool_arguments_without_double_wrapping() {
        let p = provider("https://api.openai.com/v1", ProviderProtocol::Openai);
        let mut req = json!({
            "model": "gpt-5.4",
            "messages": [
                {"role": "user", "content": "patch"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        {
                            "id": "call_raw",
                            "type": "function",
                            "function": {
                                "name": "apply_patch",
                                "arguments": "*** Begin Patch\n*** End Patch"
                            }
                        },
                        {
                            "id": "call_wrapped",
                            "type": "function",
                            "function": {
                                "name": "apply_patch",
                                "arguments": "{\"input\":\"*** Begin Patch\\n*** End Patch\"}"
                            }
                        },
                        {
                            "id": "call_other",
                            "type": "function",
                            "function": {
                                "name": "exec_command",
                                "arguments": "{\"cmd\":\"ls\"}"
                            }
                        }
                    ]
                },
                {"role": "tool", "tool_call_id": "call_raw", "content": "ok"}
            ],
            "tools": [
                {"type": "custom", "name": "apply_patch"},
                {"type": "function", "name": "exec_command"}
            ]
        });

        apply_provider_request_overrides(&p, &mut req, None).unwrap();

        let calls = req["messages"][1]["tool_calls"].as_array().unwrap();
        let raw_wrapped: Value =
            serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(
            raw_wrapped,
            json!({"input": "*** Begin Patch\n*** End Patch"})
        );
        assert_eq!(
            calls[1]["function"]["arguments"],
            "{\"input\":\"*** Begin Patch\\n*** End Patch\"}"
        );
        assert_eq!(calls[2]["function"]["arguments"], "{\"cmd\":\"ls\"}");
    }

    #[test]
    fn gemini_strips_thinking_while_preserving_reasoning_effort() {
        let gemini_p = provider(
            "https://generativelanguage.googleapis.com/v1beta/openai",
            ProviderProtocol::Openai,
        );
        let mut req = json!({
            "model": "gemini-4-hydrogen",
            "thinking": {"type": "enabled", "budget_tokens": 2048},
            "reasoning_effort": "high",
            "messages": [{"role": "user", "content": "hello"}]
        });

        apply_provider_request_overrides(&gemini_p, &mut req, None).unwrap();

        assert!(req.get("thinking").is_none());
        assert_eq!(req["reasoning_effort"], "high");
    }
}
