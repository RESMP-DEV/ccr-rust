// SPDX-License-Identifier: AGPL-3.0-or-later

//! Anthropic Messages API upstream request encoder.

use super::super::translate_request::translate_request_anthropic_to_openai;
use super::super::types::{AnthropicRequest, TryRequestError};
use super::{
    apply_request_chain, build_anthropic_projection, strip_internal_passthrough_keys,
    EncodedUpstreamRequest,
};
use crate::transform::openai_to_anthropic::OpenAiToAnthropicTransformer;
use crate::transformer::{Transformer, TransformerChain};
use serde_json::{Map, Value};

const CORE_TRANSLATED_KEYS: &[&str] = &[
    "model",
    "messages",
    "system",
    "max_tokens",
    "max_completion_tokens",
    "temperature",
    "stream",
    "tools",
    "thinking",
    "output_config",
    "reasoning_effort",
    "reasoning",
    super::super::RESPONSES_REQUEST_PASSTHROUGH_KEY,
    super::super::RESPONSES_RESPONSE_PASSTHROUGH_KEY,
];

fn has_openai_tool_role_messages(body: &Value) -> bool {
    body.get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| {
            messages
                .iter()
                .any(|message| message.get("role").and_then(Value::as_str) == Some("tool"))
        })
}

fn snapshot_preserved_extras(object: &Map<String, Value>) -> Map<String, Value> {
    let mut extras = Map::new();
    for (key, value) in object {
        if !CORE_TRANSLATED_KEYS.contains(&key.as_str()) {
            extras.insert(key.clone(), value.clone());
        }
    }
    extras
}

pub(super) async fn encode(
    request: &AnthropicRequest,
    tier: &str,
    model_name: &str,
    effective_stream: bool,
    chain: &TransformerChain,
) -> Result<EncodedUpstreamRequest, TryRequestError> {
    let projection = build_anthropic_projection(request, tier, effective_stream)?;
    let mut body = if chain.is_empty() {
        projection
    } else {
        apply_request_chain(chain.clone(), projection).await?
    };

    if has_openai_tool_role_messages(&body) {
        let (orig_thinking, orig_output_config, preserved_extras) = {
            let obj = body.as_object().ok_or_else(|| {
                TryRequestError::Other(anyhow::anyhow!(
                    "Anthropic request payload must be a JSON object"
                ))
            })?;
            (
                obj.get("thinking").cloned(),
                obj.get("output_config").cloned(),
                snapshot_preserved_extras(obj),
            )
        };

        let parsed: AnthropicRequest =
            serde_json::from_value(body).map_err(|e| TryRequestError::Other(e.into()))?;
        let openai_request = translate_request_anthropic_to_openai(&parsed, model_name);
        let openai_request_value =
            serde_json::to_value(openai_request).map_err(|e| TryRequestError::Other(e.into()))?;
        body = OpenAiToAnthropicTransformer
            .transform_request(openai_request_value)
            .map_err(TryRequestError::Other)?;

        let obj = body.as_object_mut().ok_or_else(|| {
            TryRequestError::Other(anyhow::anyhow!(
                "Normalized Anthropic request must be a JSON object"
            ))
        })?;
        // The tool-message round trip normalizes messages, not request controls.
        // Discard synthetic model defaults and translated controls before
        // restoring only those supplied on the original request.
        obj.remove("reasoning_effort");
        obj.remove("reasoning");
        obj.remove("thinking");
        obj.remove("output_config");
        if let Some(thinking) = orig_thinking {
            obj.insert("thinking".to_string(), thinking);
        }
        if let Some(output_config) = orig_output_config {
            obj.insert("output_config".to_string(), output_config);
        }
        for (key, value) in preserved_extras {
            obj.entry(key).or_insert(value);
        }
    }

    let obj = body.as_object_mut().ok_or_else(|| {
        TryRequestError::Other(anyhow::anyhow!(
            "Anthropic request payload must be a JSON object"
        ))
    })?;
    obj.remove("reasoning_effort");
    obj.remove("reasoning");
    strip_internal_passthrough_keys(obj);
    obj.insert("model".to_string(), Value::String(model_name.to_string()));
    obj.insert("stream".to_string(), Value::Bool(effective_stream));

    Ok(EncodedUpstreamRequest {
        body,
        stream: effective_stream,
        preserve_responses_response: false,
    })
}
