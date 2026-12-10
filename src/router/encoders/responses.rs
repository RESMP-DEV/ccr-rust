// SPDX-License-Identifier: AGPL-3.0-or-later

//! OpenAI Responses API upstream request encoder.

use super::super::dispatch::apply_provider_request_overrides;
use super::super::responses_protocol::{
    native_responses_request_for_model, openai_chat_request_to_responses,
};
use super::super::types::{
    AnthropicRequest, InboundPassthrough, ThoughtSignatureCache, TryRequestError,
};
use super::{openai, EncodedUpstreamRequest};
use crate::config::Provider;
use crate::transformer::TransformerChain;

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
    if passthrough.native_responses.is_some() && !chain.is_empty() {
        return Err(TryRequestError::Other(anyhow::anyhow!(
            "Responses provider '{}' cannot apply request transformers to a native Responses payload",
            provider.name
        )));
    }

    if let Some(native) = passthrough.native_responses.as_ref() {
        let mut body = native_responses_request_for_model(native, model_name)
            .map_err(TryRequestError::Other)?;
        apply_provider_request_overrides(provider, &mut body, Some(thought_signatures))?;
        return Ok(EncodedUpstreamRequest {
            body,
            stream: false,
            preserve_responses_response: true,
        });
    }

    let chat_value = openai::build_chat_value_for_responses(
        request,
        passthrough,
        tier,
        model_name,
        effective_stream,
        chain,
    )
    .await?;
    let mut body = openai_chat_request_to_responses(&chat_value, model_name)
        .map_err(TryRequestError::Other)?;
    apply_provider_request_overrides(provider, &mut body, Some(thought_signatures))?;
    Ok(EncodedUpstreamRequest {
        body,
        stream: false,
        preserve_responses_response: false,
    })
}
