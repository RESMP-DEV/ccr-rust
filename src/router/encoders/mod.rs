// SPDX-License-Identifier: AGPL-3.0-or-later

//! Explicit per-protocol upstream request encoders (`anthropic`, `openai`,
//! `responses`) replacing the conditional `openai_passthrough_body` fast-path
//! vs Anthropic round-trip split.

mod anthropic;
mod openai;
mod responses;
#[cfg(test)]
mod tests;

use super::types::{AnthropicRequest, InboundPassthrough, ThoughtSignatureCache, TryRequestError};
use crate::config::{Provider, ProviderProtocol};
use crate::transformer::{PluginStageError, TransformerChain};
use serde_json::{Map, Value};

pub(super) struct EncodedUpstreamRequest {
    pub(super) body: Value,
    pub(super) stream: bool,
    pub(super) preserve_responses_response: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn encode_for_provider(
    provider: &Provider,
    request: &AnthropicRequest,
    passthrough: &InboundPassthrough,
    tier: &str,
    model_name: &str,
    effective_stream: bool,
    chain: &TransformerChain,
    thought_signatures: &ThoughtSignatureCache,
) -> Result<EncodedUpstreamRequest, TryRequestError> {
    match provider.protocol {
        ProviderProtocol::Anthropic => {
            anthropic::encode(request, tier, model_name, effective_stream, chain).await
        }
        ProviderProtocol::Openai => {
            openai::encode(
                provider,
                request,
                passthrough,
                tier,
                model_name,
                effective_stream,
                chain,
                thought_signatures,
            )
            .await
        }
        ProviderProtocol::Responses => {
            responses::encode(
                provider,
                request,
                passthrough,
                tier,
                model_name,
                effective_stream,
                chain,
                thought_signatures,
            )
            .await
        }
    }
}

/// Run a request transformer stage off the async runtime workers.
pub(super) async fn apply_request_chain(
    chain: TransformerChain,
    req_value: Value,
) -> Result<Value, TryRequestError> {
    tokio::task::spawn_blocking(move || chain.apply_request(req_value))
        .await
        .map_err(|error| {
            TryRequestError::Other(anyhow::anyhow!("transformer stage join error: {error}"))
        })?
        .map_err(|error| {
            if error.downcast_ref::<PluginStageError>().is_some() {
                TryRequestError::PluginRejected(error)
            } else {
                TryRequestError::Other(error)
            }
        })
}

/// Serialize the canonical `AnthropicRequest` projection for a specific tier and
/// effective streaming state.
pub(super) fn build_anthropic_projection(
    request: &AnthropicRequest,
    tier: &str,
    effective_stream: bool,
) -> Result<Value, TryRequestError> {
    let mut value = serde_json::to_value(request).map_err(|e| TryRequestError::Other(e.into()))?;
    let object = value.as_object_mut().ok_or_else(|| {
        TryRequestError::Other(anyhow::anyhow!(
            "Anthropic request must serialize as a JSON object"
        ))
    })?;
    object.insert("model".to_string(), Value::String(tier.to_string()));
    object.insert("stream".to_string(), Value::Bool(effective_stream));
    Ok(value)
}

/// Remove internal Responses passthrough sentinel keys from an outgoing JSON object.
pub(super) fn strip_internal_passthrough_keys(object: &mut Map<String, Value>) {
    object.remove(super::RESPONSES_REQUEST_PASSTHROUGH_KEY);
    object.remove(super::RESPONSES_RESPONSE_PASSTHROUGH_KEY);
}
