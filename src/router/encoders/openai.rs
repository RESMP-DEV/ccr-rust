// SPDX-License-Identifier: AGPL-3.0-or-later

//! OpenAI Chat Completions upstream request encoder.

use super::super::dispatch::apply_provider_request_overrides;
use super::super::translate_request::{
    convert_anthropic_tools_to_openai, translate_request_anthropic_to_openai,
};
use super::super::types::{
    AnthropicRequest, InboundPassthrough, ThoughtSignatureCache, TryRequestError,
};
use super::{
    apply_request_chain, build_anthropic_projection, strip_internal_passthrough_keys,
    EncodedUpstreamRequest,
};
use crate::config::Provider;
use crate::transformer::TransformerChain;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

fn extract_tool_strict_map(tools: Option<&Value>) -> HashMap<String, Value> {
    let mut strict_by_name = HashMap::new();
    let Some(items) = tools.and_then(Value::as_array) else {
        return strict_by_name;
    };
    for tool in items {
        let Some(obj) = tool.as_object() else {
            continue;
        };
        if let Some(func) = obj.get("function").and_then(Value::as_object) {
            if let (Some(name), Some(strict)) = (
                func.get("name").and_then(Value::as_str),
                func.get("strict").filter(|v| !v.is_null()),
            ) {
                strict_by_name.insert(name.to_string(), strict.clone());
            }
        } else if let (Some(name), Some(strict)) = (
            obj.get("name").and_then(Value::as_str),
            obj.get("strict").filter(|v| !v.is_null()),
        ) {
            strict_by_name.insert(name.to_string(), strict.clone());
        }
    }
    strict_by_name
}

fn convert_anthropic_tools_preserving_strict(
    anthropic_tools: &[Value],
    existing_openai_tools: Option<&Value>,
) -> Value {
    let strict_by_name = extract_tool_strict_map(existing_openai_tools);
    let mut converted =
        convert_anthropic_tools_to_openai(&Some(anthropic_tools.to_vec())).unwrap_or_default();
    for tool in &mut converted {
        let Some(func) = tool.get_mut("function").and_then(Value::as_object_mut) else {
            continue;
        };
        let Some(name) = func.get("name").and_then(Value::as_str) else {
            continue;
        };
        if let Some(strict) = strict_by_name.get(name) {
            func.entry("strict".to_string())
                .or_insert_with(|| strict.clone());
        }
    }
    Value::Array(converted)
}

fn anthropic_tool_choice_to_openai(choice: &Value) -> Option<Value> {
    match choice {
        Value::String(s) => match s.as_str() {
            "any" => Some(Value::String("required".to_string())),
            "auto" | "none" | "required" => Some(Value::String(s.clone())),
            _ => None,
        },
        Value::Object(map) => match map.get("type").and_then(Value::as_str) {
            Some("auto") => Some(Value::String("auto".to_string())),
            Some("any") => Some(Value::String("required".to_string())),
            Some("none") => Some(Value::String("none".to_string())),
            Some("tool") => map
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(|name| {
                    json!({
                        "type": "function",
                        "function": { "name": name }
                    })
                }),
            Some("function") => {
                if map.get("function").is_some_and(Value::is_object) {
                    Some(choice.clone())
                } else {
                    map.get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                        .map(|name| {
                            json!({
                                "type": "function",
                                "function": { "name": name }
                            })
                        })
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn merge_transformer_mutations_onto_chat(
    body: &mut Map<String, Value>,
    before: &Value,
    after: &Value,
    model_name: &str,
) -> Result<(), TryRequestError> {
    // 1. max_tokens / max_completion_tokens
    if after.get("max_tokens") != before.get("max_tokens") {
        let use_completion_tokens =
            body.contains_key("max_completion_tokens") && !body.contains_key("max_tokens");
        let target_key = if use_completion_tokens {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        match after.get("max_tokens").filter(|v| !v.is_null()) {
            Some(new_max) => {
                body.insert(target_key.to_string(), new_max.clone());
            }
            None => {
                body.remove(target_key);
            }
        }
    }

    // 2. tools (convert back to OpenAI function schema while carrying over `strict`)
    if after.get("tools") != before.get("tools") {
        match after.get("tools").and_then(Value::as_array) {
            Some(after_tools) => {
                let converted =
                    convert_anthropic_tools_preserving_strict(after_tools, body.get("tools"));
                body.insert("tools".to_string(), converted);
            }
            None => {
                body.remove("tools");
            }
        }
    }

    // 3. messages (only re-translate when a transformer actually modified messages)
    if after.get("messages") != before.get("messages") {
        let after_req: AnthropicRequest =
            serde_json::from_value(after.clone()).map_err(|e| TryRequestError::Other(e.into()))?;
        let translated = translate_request_anthropic_to_openai(&after_req, model_name);
        let messages_val = serde_json::to_value(&translated.messages)
            .map_err(|e| TryRequestError::Other(e.into()))?;
        body.insert("messages".to_string(), messages_val);
    }

    // 4. OpenAI-relevant transformer-added or modified keys
    for key in [
        "reasoning_split",
        "reasoning_effort",
        "thinking",
        "temperature",
        "top_p",
        "stop",
    ] {
        if after.get(key) != before.get(key) {
            if key == "reasoning_effort"
                && before.get(key).is_none()
                && body.get(key).is_some_and(|v| !v.is_null())
            {
                // Keep caller's explicit OpenAI reasoning_effort when a transformer
                // only injected a default because the Anthropic projection omitted it.
                continue;
            }
            match after.get(key).filter(|v| !v.is_null()) {
                Some(value) => {
                    body.insert(key.to_string(), value.clone());
                }
                None if before.get(key).is_some() => {
                    body.remove(key);
                }
                None => {}
            }
        }
    }

    if after.get("stop_sequences") != before.get("stop_sequences") {
        match after.get("stop_sequences").filter(|v| !v.is_null()) {
            Some(value) => {
                body.insert("stop".to_string(), value.clone());
            }
            None if before.get("stop_sequences").is_some() => {
                body.remove("stop");
            }
            None => {}
        }
    }

    // 5. Intentional removals of Anthropic-only metadata/headers
    for key in [
        "metadata",
        "anthropic-beta",
        "anthropic-version",
        "anthropic_version",
    ] {
        if before.get(key).is_some() && after.get(key).is_none() {
            body.remove(key);
        }
    }

    Ok(())
}

fn finalize_chat_json_object(
    obj: &mut Map<String, Value>,
    model_name: &str,
    effective_stream: bool,
    strip_previous_response_id: bool,
) {
    obj.insert("model".to_string(), Value::String(model_name.to_string()));
    obj.insert("stream".to_string(), Value::Bool(effective_stream));

    if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            if let Some(message_obj) = message.as_object_mut() {
                // `reasoning_blocks` is an internal round-trip carrier. OpenAI
                // and Responses providers receive their native reasoning items
                // or fields, not CCR's Anthropic-signature compatibility shape.
                message_obj.remove("reasoning_blocks");
            }
        }
    }

    strip_internal_passthrough_keys(obj);
    if strip_previous_response_id {
        obj.remove("previous_response_id");
    }
}

#[allow(clippy::too_many_arguments)]
async fn encode_openai_chat_value(
    request: &AnthropicRequest,
    passthrough: &InboundPassthrough,
    tier: &str,
    model_name: &str,
    effective_stream: bool,
    chain: &TransformerChain,
    strip_previous_response_id: bool,
) -> Result<Value, TryRequestError> {
    if let Some(chat_body) = passthrough.openai_chat.as_ref() {
        let mut body = chat_body.clone();
        if !body.is_object() {
            return Err(TryRequestError::Other(anyhow::anyhow!(
                "OpenAI chat passthrough payload must be a JSON object"
            )));
        }

        if !chain.is_empty() {
            let before = build_anthropic_projection(request, tier, effective_stream)?;
            let after = apply_request_chain(chain.clone(), before.clone()).await?;
            if !after.is_object() {
                return Err(TryRequestError::Other(anyhow::anyhow!(
                    "Transformed request payload must be a JSON object"
                )));
            }
            let obj = body
                .as_object_mut()
                .expect("validated chat_body is a JSON object");
            merge_transformer_mutations_onto_chat(obj, &before, &after, model_name)?;
        }

        let obj = body
            .as_object_mut()
            .expect("validated chat_body is a JSON object");
        finalize_chat_json_object(
            obj,
            model_name,
            effective_stream,
            strip_previous_response_id,
        );
        return Ok(body);
    }

    // Inbound `/v1/messages` path
    let projection = build_anthropic_projection(request, tier, effective_stream)?;
    let after = if chain.is_empty() {
        projection
    } else {
        apply_request_chain(chain.clone(), projection).await?
    };

    let anthropic_req: AnthropicRequest =
        serde_json::from_value(after.clone()).map_err(|e| TryRequestError::Other(e.into()))?;
    let openai_req = translate_request_anthropic_to_openai(&anthropic_req, model_name);
    let mut body =
        serde_json::to_value(&openai_req).map_err(|e| TryRequestError::Other(e.into()))?;

    let obj = body.as_object_mut().ok_or_else(|| {
        TryRequestError::Other(anyhow::anyhow!(
            "Translated OpenAI request must serialize as a JSON object"
        ))
    })?;

    if let Some(top_p) = after.get("top_p").filter(|v| !v.is_null()) {
        obj.insert("top_p".to_string(), top_p.clone());
    }
    if let Some(stop) = after.get("stop_sequences").filter(|v| !v.is_null()) {
        obj.insert("stop".to_string(), stop.clone());
    } else if let Some(stop) = after.get("stop").filter(|v| !v.is_null()) {
        obj.entry("stop".to_string())
            .or_insert_with(|| stop.clone());
    }
    if let Some(choice) = after
        .get("tool_choice")
        .filter(|v| !v.is_null())
        .and_then(anthropic_tool_choice_to_openai)
    {
        obj.insert("tool_choice".to_string(), choice);
    }
    if let Some(reasoning_split) = after.get("reasoning_split").filter(|v| !v.is_null()) {
        obj.insert("reasoning_split".to_string(), reasoning_split.clone());
    }
    if !obj.contains_key("reasoning_effort") {
        if let Some(reasoning_effort) = after.get("reasoning_effort").filter(|v| !v.is_null()) {
            obj.insert("reasoning_effort".to_string(), reasoning_effort.clone());
        }
    }
    if !obj.contains_key("thinking") {
        if let Some(thinking) = after.get("thinking").filter(|v| !v.is_null()) {
            obj.insert("thinking".to_string(), thinking.clone());
        }
    }

    finalize_chat_json_object(
        obj,
        model_name,
        effective_stream,
        strip_previous_response_id,
    );
    Ok(body)
}

pub(super) async fn build_chat_value_for_responses(
    request: &AnthropicRequest,
    passthrough: &InboundPassthrough,
    tier: &str,
    model_name: &str,
    effective_stream: bool,
    chain: &TransformerChain,
) -> Result<Value, TryRequestError> {
    encode_openai_chat_value(
        request,
        passthrough,
        tier,
        model_name,
        effective_stream,
        chain,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn encode_chat_body(
    provider: &Provider,
    request: &AnthropicRequest,
    passthrough: &InboundPassthrough,
    tier: &str,
    model_name: &str,
    effective_stream: bool,
    chain: &TransformerChain,
    thought_signatures: &ThoughtSignatureCache,
    strip_previous_response_id: bool,
) -> Result<EncodedUpstreamRequest, TryRequestError> {
    let mut body = encode_openai_chat_value(
        request,
        passthrough,
        tier,
        model_name,
        effective_stream,
        chain,
        strip_previous_response_id,
    )
    .await?;
    apply_provider_request_overrides(provider, &mut body, Some(thought_signatures))?;
    Ok(EncodedUpstreamRequest {
        body,
        stream: effective_stream,
        preserve_responses_response: false,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn encode(
    provider: &Provider,
    request: &AnthropicRequest,
    passthrough: &InboundPassthrough,
    tier: &str,
    model_name: &str,
    effective_stream: bool,
    chain: &TransformerChain,
    thought_signatures: &ThoughtSignatureCache,
) -> Result<EncodedUpstreamRequest, TryRequestError> {
    encode_chat_body(
        provider,
        request,
        passthrough,
        tier,
        model_name,
        effective_stream,
        chain,
        thought_signatures,
        true,
    )
    .await
}
