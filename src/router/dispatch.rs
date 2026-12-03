// SPDX-License-Identifier: AGPL-3.0-or-later
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;
use tracing::{trace, warn};

use super::responses_protocol::{
    openai_chat_request_to_responses, responses_response_to_openai_chat,
};
use super::streaming::{
    stream_anthropic_response_with_tracking, stream_response_translated, BoxByteStream,
};
use super::translate_request::translate_request_anthropic_to_openai;
use super::translate_response::{build_transformer_chain, translate_response_openai_to_anthropic};
use super::types::*;
use crate::config::{Config, ProviderProtocol};
use crate::debug_capture::{CaptureBuilder, DebugCapture};
use crate::metrics::{
    record_cost, record_rate_limit_backoff, record_rate_limit_hit, record_usage, verify_token_usage,
};
use crate::ratelimit::RateLimitTracker;
use crate::sse::{SseFrameDecoder, StreamVerifyCtx};
use crate::transform::minimax::{is_m3_model, is_minimax_provider_name, MINIMAX_M3_1_FLASH};
use crate::transform::openai_to_anthropic::OpenAiToAnthropicTransformer;
use crate::transformer::{Transformer, TransformerChain, TransformerRegistry};
use futures::StreamExt;

fn sanitized_capture_headers(headers: &reqwest::header::HeaderMap) -> serde_json::Value {
    let mut values = serde_json::Map::new();
    for (name, value) in headers.iter().take(64) {
        let normalized = name.as_str().to_ascii_lowercase();
        let sensitive = matches!(
            normalized.as_str(),
            "authorization" | "proxy-authorization" | "cookie" | "set-cookie"
        ) || normalized.contains("api-key")
            || normalized.contains("apikey")
            || normalized.contains("credential")
            || normalized.ends_with("-token")
            || normalized.ends_with("_token");
        let rendered = if sensitive {
            "[REDACTED]".to_string()
        } else {
            value
                .to_str()
                .unwrap_or("[NON_UTF8]")
                .chars()
                .take(512)
                .collect()
        };
        values.insert(
            name.as_str().to_string(),
            serde_json::Value::String(rendered),
        );
    }
    serde_json::Value::Object(values)
}

/// Normalize the success envelope used by some OpenAI-compatible gateways.
///
/// Some gateways return non-streaming OpenAI or Responses payloads inside
/// `{"success":true,"data":{...}}`. Normalize only an unambiguous response or
/// error payload so unrelated provider metadata remains untouched.
fn normalize_openai_response_body(body: bytes::Bytes) -> bytes::Bytes {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    if value.get("success").and_then(serde_json::Value::as_bool) != Some(true) {
        return body;
    }
    let Some(data) = value.get("data") else {
        return body;
    };
    if data
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .is_none()
        && data
            .get("output")
            .and_then(serde_json::Value::as_array)
            .is_none()
        && !data.get("error").is_some_and(|error| !error.is_null())
    {
        return body;
    }

    serde_json::to_vec(data).map_or(body, bytes::Bytes::from)
}

async fn persist_debug_capture(
    capture: Option<&Arc<DebugCapture>>,
    builder: Option<CaptureBuilder>,
    status: u16,
    response_body: &str,
    response_headers: Option<serde_json::Value>,
    error: Option<String>,
) {
    if let (Some(capture), Some(builder)) = (capture, builder) {
        let interaction = builder.complete(status, response_body, response_headers, error);
        if let Err(capture_err) = capture.record(interaction).await {
            warn!("Failed to record debug capture: {}", capture_err);
        }
    }
}

/// Peek at the first chunk of a streaming response to detect error payloads
/// wrapped in HTTP 200 (e.g. Z.AI returns quota errors as raw JSON in a
/// `text/event-stream` body).  Returns `Err` if an error is found, or a
/// `BoxByteStream` with the peeked bytes prepended for normal processing.
///
/// Uses a short timeout so that legitimate slow-start streams are not
/// penalised — error responses arrive near-instantly whereas real model
/// inference may take seconds for the first token.
///
/// Accumulates bytes in a loop (within the timeout window) to handle TCP
/// fragmentation — a single `resp.chunk()` may not contain a complete SSE
/// frame or JSON object.
const MAX_STREAM_PEEK_BYTES: usize = 1024 * 1024;

fn embedded_stream_error(payload: &str) -> Option<(String, String)> {
    let trimmed = payload.trim();
    let json_candidate = if trimmed.starts_with('{') {
        Some(trimmed.to_string())
    } else {
        trimmed
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .filter(|d| d.starts_with('{'))
            .map(|d| d.to_string())
    };

    let candidate = json_candidate?;
    let json = serde_json::from_str::<serde_json::Value>(&candidate).ok()?;
    let error = json.get("error").filter(|error| !error.is_null())?;
    let msg = error["message"]
        .as_str()
        .or_else(|| error.as_str())
        .unwrap_or("Unknown error in stream body")
        .to_string();
    let code = error["code"]
        .as_str()
        .map(str::to_string)
        .or_else(|| error.get("code").map(serde_json::Value::to_string))
        .unwrap_or_else(|| "unknown".to_string());
    Some((code, msg))
}

async fn check_stream_for_embedded_error(
    mut resp: reqwest::Response,
    tier_name: &str,
    first_event_timeout: Duration,
) -> Result<BoxByteStream, TryRequestError> {
    let deadline = tokio::time::Instant::now() + first_event_timeout;
    let mut buf = Vec::new();
    let mut decoder = SseFrameDecoder::new();

    loop {
        match tokio::time::timeout_at(deadline, resp.chunk()).await {
            Ok(Ok(Some(bytes))) => {
                buf.extend_from_slice(&bytes);
                if buf.len() > MAX_STREAM_PEEK_BYTES {
                    return Err(TryRequestError::Other(anyhow::anyhow!(
                        "CCR stream first event peek exceeded {} bytes on {}",
                        MAX_STREAM_PEEK_BYTES,
                        tier_name
                    )));
                }
                let text = String::from_utf8_lossy(&buf);
                let trimmed = text.trim();

                if trimmed.starts_with('{') && trimmed.ends_with('}') {
                    break;
                }

                let mut saw_data_frame = false;
                for frame in decoder.push(&bytes) {
                    let data = frame.data.trim();
                    if data.is_empty() {
                        continue;
                    }
                    saw_data_frame = true;
                    if let Some((code, msg)) = embedded_stream_error(data) {
                        warn!(
                            tier = tier_name,
                            error_code = code,
                            "Provider returned error in 200 stream body: {}",
                            msg
                        );
                        return Err(TryRequestError::Other(anyhow::anyhow!(
                            "Provider error in 200 stream (code {}): {}",
                            code,
                            msg
                        )));
                    }
                }
                if saw_data_frame {
                    break;
                }
            }
            Ok(Ok(None)) => {
                if buf.is_empty() {
                    let empty: BoxByteStream =
                        Box::pin(futures::stream::empty::<Result<bytes::Bytes, reqwest::Error>>());
                    return Ok(empty);
                }
                break;
            }
            Ok(Err(e)) => return Err(TryRequestError::Other(e.into())),
            Err(_timeout) => {
                return Err(TryRequestError::Other(anyhow::anyhow!(
                    "CCR stream first event timeout on {} after {}ms",
                    tier_name,
                    first_event_timeout.as_millis()
                )));
            }
        }
    }

    let text = String::from_utf8_lossy(&buf);
    if let Some((code, msg)) = embedded_stream_error(&text) {
        warn!(
            tier = tier_name,
            error_code = code,
            "Provider returned error in 200 stream body: {}",
            msg
        );
        return Err(TryRequestError::Other(anyhow::anyhow!(
            "Provider error in 200 stream (code {}): {}",
            code,
            msg
        )));
    }

    let peeked = bytes::Bytes::from(buf);
    let rest = resp.bytes_stream();
    let first = futures::stream::once(async move { Ok(peeked) });
    let stream: BoxByteStream = Box::pin(first.chain(rest));
    Ok(stream)
}

/// Check a non-streaming response body for an embedded error in a 200.
fn check_body_for_embedded_error(body: &[u8], tier_name: &str) -> Result<(), TryRequestError> {
    if let Ok(json) = serde_json::from_slice::<serde_json::Value>(body) {
        if let Some(error) = json.get("error").filter(|error| !error.is_null()) {
            let msg = error["message"]
                .as_str()
                .or_else(|| error.as_str())
                .unwrap_or("Unknown error in response body");
            let code = error["code"]
                .as_str()
                .map(str::to_string)
                .or_else(|| error.get("code").map(serde_json::Value::to_string))
                .unwrap_or_else(|| "unknown".to_string());
            warn!(
                tier = tier_name,
                error_code = %code,
                "Provider returned error in 200 body: {}",
                msg
            );
            return Err(TryRequestError::Other(anyhow::anyhow!(
                "Provider error in 200 body (code {}): {}",
                code,
                msg
            )));
        }
    }
    Ok(())
}

/// Extract rate limit information from upstream response headers.
pub(super) fn extract_rate_limit_headers(
    resp: &reqwest::Response,
) -> (Option<u32>, Option<std::time::Instant>) {
    let remaining = resp
        .headers()
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u32>().ok());

    let reset_at = resp
        .headers()
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .and_then(reset_at_from_unix_timestamp);

    (remaining, reset_at)
}

fn reset_at_from_unix_timestamp(timestamp: u64) -> Option<std::time::Instant> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    std::time::Instant::now().checked_add(std::time::Duration::from_secs(
        timestamp.saturating_sub(now),
    ))
}

pub(super) struct TryRequestArgs<'a> {
    pub(super) config: &'a Config,
    pub(super) registry: &'a TransformerRegistry,
    pub(super) request: &'a AnthropicRequest,
    pub(super) tier: &'a str,
    pub(super) tier_name: &'a str,
    pub(super) local_estimate: u64,
    pub(super) stream_first_event_timeout: Duration,
    pub(super) stream_idle_timeout: Duration,
    pub(super) ratelimit_tracker: Arc<RateLimitTracker>,
    pub(super) admission_permit: crate::admission::AdmissionPermit,
    pub(super) debug_capture: Option<Arc<DebugCapture>>,
    /// Original OpenAI request body for passthrough to OpenAI-compatible backends.
    pub(super) openai_passthrough_body: Option<&'a serde_json::Value>,
    /// Render refusal-only Responses results as text for native Anthropic clients.
    pub(super) render_refusal_as_anthropic_text: bool,
}

/// Resolve the model id that goes on the wire for one provider.
///
/// A provider-level `modelMap` wins over every built-in rule: it is the
/// operator's explicit statement of which upstream model serves a requested
/// id, so a retired model name can be aliased onto its successor without
/// changing client pins.
///
/// Otherwise every MiniMax M3-family request is pinned to the official M3.1
/// Flash ID. MiniMax originally returned the older M3 model for the shorter
/// M3.1 alias. On 2026-10-19 its catalog lists `MiniMax-M3.1-Flash` and both
/// M3.1 IDs self-report distinctly. Canonicalize legacy M3 aliases and
/// preview pins to the official non-preview deployment so existing routes
/// follow the launch.
pub(crate) fn canonical_model_name<'a>(
    provider: &crate::config::Provider,
    model_name: &'a str,
) -> Cow<'a, str> {
    // The mapped id is owned by the provider config, whose lifetime is not
    // tied to `model_name`, so it is copied into an owned value rather than
    // borrowed. Only mapped routes pay for it; unmapped routes stay borrowed.
    if let Some(mapped) = crate::config::model_map::resolve(provider, model_name) {
        return Cow::Owned(mapped.to_string());
    }
    if is_minimax_provider_name(&provider.name, &provider.api_base_url) && is_m3_model(model_name) {
        Cow::Borrowed(MINIMAX_M3_1_FLASH)
    } else {
        Cow::Borrowed(model_name)
    }
}

/// Classify a transformer-stage error for the router.
///
/// A fail-mode plugin error is request-fatal: it must not be retried on the
/// same tier and must not cascade to a tier whose chain may omit the plugin.
pub(crate) fn map_transform_error(error: anyhow::Error) -> TryRequestError {
    if error
        .downcast_ref::<crate::transformer::PluginStageError>()
        .is_some()
    {
        TryRequestError::PluginRejected(error)
    } else {
        TryRequestError::Other(error)
    }
}

/// Run a request transformer stage off the async runtime workers.
///
/// A plugin stage blocks for its full timeout, so running it inline parks a
/// Tokio worker and can starve unrelated requests, health, and metrics.
pub(crate) async fn apply_request_offloaded(
    chain: TransformerChain,
    request: serde_json::Value,
) -> Result<serde_json::Value, TryRequestError> {
    tokio::task::spawn_blocking(move || chain.apply_request(request))
        .await
        .map_err(|error| {
            TryRequestError::Other(anyhow::anyhow!("transformer stage join error: {error}"))
        })?
        .map_err(map_transform_error)
}

/// Run a response transformer stage off the async runtime workers.
pub(crate) async fn apply_response_offloaded(
    chain: TransformerChain,
    response: serde_json::Value,
) -> Result<serde_json::Value, TryRequestError> {
    tokio::task::spawn_blocking(move || chain.apply_response(response))
        .await
        .map_err(|error| {
            TryRequestError::Other(anyhow::anyhow!("transformer stage join error: {error}"))
        })?
        .map_err(map_transform_error)
}

pub(super) async fn try_request(args: TryRequestArgs<'_>) -> Result<Response, TryRequestError> {
    let TryRequestArgs {
        config,
        registry,
        request,
        tier,
        tier_name,
        local_estimate,
        stream_first_event_timeout,
        stream_idle_timeout,
        ratelimit_tracker,
        admission_permit,
        debug_capture,
        openai_passthrough_body,
        render_refusal_as_anthropic_text,
    } = args;
    let provider = config.resolve_provider(tier).ok_or_else(|| {
        TryRequestError::Other(anyhow::anyhow!("Provider not found for tier: {}", tier))
    })?;

    // Extract the actual model name from the tier (format: "provider,model"),
    // then pin the historical MiniMax M3 family to the official M3.1 Flash
    // ID. MiniMax aliases have served different generations.
    let requested_model_name = tier.split(',').nth(1).unwrap_or(tier);
    let model_name = canonical_model_name(provider, requested_model_name);

    // Build the transformer chain against the *requested* model name so
    // model-keyed configuration (per-model transformer overrides and pricing
    // entries) still resolves for routes that use a MiniMax alias. The
    // canonical name is only what goes on the wire.
    let chain = build_transformer_chain(registry, provider, requested_model_name);

    // Native Responses payloads intentionally retain fields that have no
    // lossless Anthropic or Chat Completions representation. Existing request
    // transformers operate on the Anthropic-shaped request, so combining the
    // two would silently drop inputs such as files, hosted tools, text.format,
    // and metadata. Reject this incompatible route instead of forwarding a
    // lossy reconstruction; ordinary Chat clients may still use a transformed
    // Responses provider through the conversion path below.
    if provider.protocol == ProviderProtocol::Responses
        && !chain.is_empty()
        && openai_passthrough_body
            .and_then(|body| body.get(super::RESPONSES_REQUEST_PASSTHROUGH_KEY))
            .is_some()
    {
        return Err(TryRequestError::Other(anyhow::anyhow!(
            "Responses provider '{}' cannot apply request transformers to a native Responses payload",
            provider.name
        )));
    }

    // Apply request transformers if chain is not empty
    let transformed_request = if chain.is_empty() {
        serde_json::to_value(request).map_err(|e| TryRequestError::Other(e.into()))?
    } else {
        let req_value =
            serde_json::to_value(request).map_err(|e| TryRequestError::Other(e.into()))?;
        apply_request_offloaded(chain.clone(), req_value).await?
    };

    // Only use passthrough when the chain has no transformers (transformers may
    // modify the Anthropic-shaped payload in ways we need to honour).
    let effective_passthrough = if chain.is_empty() {
        openai_passthrough_body.cloned()
    } else {
        None
    };

    match provider.protocol {
        ProviderProtocol::Openai | ProviderProtocol::Responses => {
            try_request_via_openai_protocol(
                config,
                provider,
                TryRequestProtocolArgs {
                    transformed_request,
                    model_name: model_name.as_ref(),
                    tier_name,
                    ratelimit_key: tier,
                    local_estimate,
                    stream_first_event_timeout,
                    stream_idle_timeout,
                    ratelimit_tracker,
                    admission_permit,
                    chain,
                    debug_capture,
                    openai_passthrough_body: effective_passthrough,
                    render_refusal_as_anthropic_text,
                },
            )
            .await
        }
        ProviderProtocol::Anthropic => {
            try_request_via_anthropic_protocol(
                config,
                provider,
                TryRequestProtocolArgs {
                    transformed_request,
                    model_name: model_name.as_ref(),
                    tier_name,
                    ratelimit_key: tier,
                    local_estimate,
                    stream_first_event_timeout,
                    stream_idle_timeout,
                    ratelimit_tracker,
                    admission_permit,
                    chain,
                    debug_capture,
                    openai_passthrough_body: None,
                    render_refusal_as_anthropic_text,
                },
            )
            .await
        }
    }
}

pub(super) struct TryRequestProtocolArgs<'a> {
    pub(super) transformed_request: serde_json::Value,
    pub(super) model_name: &'a str,
    pub(super) tier_name: &'a str,
    /// Rate-limit state key for this attempt. This is the full
    /// `provider,model` route rather than the provider name, so backoff
    /// incurred by one model never blocks a sibling model on the same
    /// provider account.
    pub(super) ratelimit_key: &'a str,
    pub(super) local_estimate: u64,
    pub(super) stream_first_event_timeout: Duration,
    pub(super) stream_idle_timeout: Duration,
    pub(super) ratelimit_tracker: Arc<RateLimitTracker>,
    pub(super) admission_permit: crate::admission::AdmissionPermit,
    pub(super) chain: TransformerChain,
    pub(super) debug_capture: Option<Arc<DebugCapture>>,
    /// Original OpenAI body for direct passthrough (skips Anthropic round-trip).
    pub(super) openai_passthrough_body: Option<serde_json::Value>,
    pub(super) render_refusal_as_anthropic_text: bool,
}

pub(crate) const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";

mod provider_overrides;
use provider_overrides::apply_provider_request_overrides;

pub(crate) fn provider_endpoint_url(provider: &crate::config::Provider, endpoint: &str) -> String {
    let base = provider.api_base_url.trim_end_matches('/');
    let endpoint = endpoint.trim_start_matches('/');
    let endpoint_path = format!("/{endpoint}");
    if base == endpoint || base.ends_with(&endpoint_path) {
        base.to_string()
    } else {
        format!("{}/{}", base, endpoint)
    }
}

pub(super) fn provider_openai_chat_completions_url(provider: &crate::config::Provider) -> String {
    provider_endpoint_url(provider, "chat/completions")
}

pub(crate) fn provider_anthropic_messages_url(provider: &crate::config::Provider) -> String {
    provider_endpoint_url(provider, "messages")
}

pub(super) fn reqwest_status_to_axum(status: reqwest::StatusCode) -> StatusCode {
    StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY)
}

pub(super) fn insert_ccr_tier_header(response: &mut Response, tier_name: &str) {
    response.headers_mut().insert(
        "x-ccr-tier",
        tier_name
            .parse()
            .unwrap_or(axum::http::HeaderValue::from_static("unknown")),
    );
}

pub(crate) fn build_openai_headers(
    provider: &crate::config::Provider,
) -> Result<reqwest::header::HeaderMap, TryRequestError> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "Authorization",
        format!("Bearer {}", provider.api_key).parse().map_err(
            |e: reqwest::header::InvalidHeaderValue| {
                TryRequestError::Other(anyhow::anyhow!("{}", e))
            },
        )?,
    );
    headers.insert(
        "Content-Type",
        "application/json"
            .parse()
            .map_err(|e: reqwest::header::InvalidHeaderValue| {
                TryRequestError::Other(anyhow::anyhow!("{}", e))
            })?,
    );

    // OpenRouter attribution headers for usage tracking
    // See: https://openrouter.ai/docs/api-reference/overview
    if provider.name.to_lowercase() == "openrouter"
        || provider.api_base_url.contains("openrouter.ai")
    {
        headers.insert(
            "HTTP-Referer",
            "https://github.com/RESMP-DEV/ccr-rust".parse().map_err(
                |e: reqwest::header::InvalidHeaderValue| {
                    TryRequestError::Other(anyhow::anyhow!("{}", e))
                },
            )?,
        );
        headers.insert(
            "X-Title",
            "ccr-rust"
                .parse()
                .map_err(|e: reqwest::header::InvalidHeaderValue| {
                    TryRequestError::Other(anyhow::anyhow!("{}", e))
                })?,
        );
    }

    // Merge provider-level extra headers (e.g., User-Agent for Kimi).
    if let Some(ref extra) = provider.extra_headers {
        for (key, value) in extra {
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(key.as_bytes()),
                value.parse::<reqwest::header::HeaderValue>(),
            ) {
                headers.insert(name, val);
            }
        }
    }

    Ok(headers)
}

pub(crate) fn build_anthropic_headers(
    provider: &crate::config::Provider,
) -> Result<reqwest::header::HeaderMap, TryRequestError> {
    let mut headers = reqwest::header::HeaderMap::new();
    match provider
        .auth_header
        .as_deref()
        .unwrap_or("x-api-key")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "x-api-key" => {
            headers.insert(
                "x-api-key",
                provider
                    .api_key
                    .parse()
                    .map_err(|e: reqwest::header::InvalidHeaderValue| {
                        TryRequestError::Other(anyhow::anyhow!("{}", e))
                    })?,
            );
        }
        "authorization" | "bearer" | "authorization-bearer" => {
            headers.insert(
                "Authorization",
                format!("Bearer {}", provider.api_key).parse().map_err(
                    |e: reqwest::header::InvalidHeaderValue| {
                        TryRequestError::Other(anyhow::anyhow!("{}", e))
                    },
                )?,
            );
        }
        other => {
            return Err(TryRequestError::Other(anyhow::anyhow!(
                "Unsupported Anthropic auth_header '{}'",
                other
            )));
        }
    }
    headers.insert(
        "anthropic-version",
        provider
            .anthropic_version
            .as_deref()
            .unwrap_or(DEFAULT_ANTHROPIC_VERSION)
            .parse()
            .map_err(|e: reqwest::header::InvalidHeaderValue| {
                TryRequestError::Other(anyhow::anyhow!("{}", e))
            })?,
    );
    headers.insert(
        "Content-Type",
        "application/json"
            .parse()
            .map_err(|e: reqwest::header::InvalidHeaderValue| {
                TryRequestError::Other(anyhow::anyhow!("{}", e))
            })?,
    );

    // Merge provider-level extra headers (e.g., User-Agent for Kimi).
    if let Some(ref extra) = provider.extra_headers {
        for (key, value) in extra {
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(key.as_bytes()),
                value.parse::<reqwest::header::HeaderValue>(),
            ) {
                headers.insert(name, val);
            }
        }
    }

    Ok(headers)
}

fn should_preserve_responses_response(
    protocol: ProviderProtocol,
    openai_passthrough_body: Option<&serde_json::Value>,
) -> bool {
    protocol == ProviderProtocol::Responses
        && openai_passthrough_body
            .and_then(|body| body.get(super::RESPONSES_REQUEST_PASSTHROUGH_KEY))
            .is_some()
}

/// Build the upstream failure error, appending the credential-placeholder
/// hint on 401s. Shared by both protocol paths so their messages stay in
/// lockstep.
fn is_context_window_rejection(body: &str) -> bool {
    let normalized = body.to_ascii_lowercase();
    [
        "prompt is too long",
        "context_length_exceeded",
        "maximum context length",
        "context window",
    ]
    .iter()
    .any(|signature| normalized.contains(signature))
}

fn provider_upstream_error(
    status: reqwest::StatusCode,
    url: &str,
    body: &str,
    provider: &crate::config::Provider,
) -> TryRequestError {
    let credential_hint = if status == reqwest::StatusCode::UNAUTHORIZED {
        credential_placeholder_hint(provider).unwrap_or_default()
    } else {
        ""
    };
    let error = anyhow::anyhow!(
        "Provider returned {} from {}: {}{}",
        status,
        url,
        body,
        credential_hint
    );
    // Auth, billing, permission, unknown-model, and deterministic validation
    // failures are properties of the request. Retrying the same tier cannot
    // change them and can consume provider rate budget. Context-window errors
    // are the deliberate exception: a larger-context later tier may serve.
    match status.as_u16() {
        400 | 401..=404 | 422 if !is_context_window_rejection(body) => {
            TryRequestError::Rejected(status.as_u16(), error)
        }
        _ => TryRequestError::Other(error),
    }
}

/// A 401 from a provider whose configured credentials still contain an
/// unexpanded env placeholder almost always means the router was started
/// without its credential environment rather than the key being invalid.
fn credential_placeholder_hint(provider: &crate::config::Provider) -> Option<&'static str> {
    let has_placeholder = crate::config::contains_env_placeholder(&provider.api_key)
        || provider.extra_headers.as_ref().is_some_and(|headers| {
            headers
                .values()
                .any(|value| crate::config::contains_env_placeholder(value))
        });
    has_placeholder.then_some(
        " (the configured api_key or an extra header is an unexpanded env placeholder; restart via the credential launcher or export the variable)"
    )
}

pub(super) async fn try_request_via_openai_protocol(
    config: &Config,
    provider: &crate::config::Provider,
    args: TryRequestProtocolArgs<'_>,
) -> Result<Response, TryRequestError> {
    let TryRequestProtocolArgs {
        transformed_request,
        model_name,
        tier_name,
        ratelimit_key,
        local_estimate,
        stream_first_event_timeout,
        stream_idle_timeout,
        ratelimit_tracker,
        admission_permit,
        chain,
        debug_capture,
        openai_passthrough_body,
        render_refusal_as_anthropic_text,
    } = args;

    // Snapshot the route's 429 generation before dispatch so a later success
    // cannot clear a backoff recorded by an overlapping request's 429.
    let ratelimit_generation = ratelimit_tracker.generation(ratelimit_key);

    let url = if provider.protocol == ProviderProtocol::Responses {
        provider_endpoint_url(provider, "responses")
    } else {
        provider_openai_chat_completions_url(provider)
    };
    let headers = build_openai_headers(provider)?;

    // Fast path: when the inbound request was already OpenAI-formatted (Codex
    // frontend) and no transformers need to modify it, reuse the original body
    // directly with only a model-name swap.  This eliminates the wasteful
    // OpenAI → Anthropic → deserialize → translate → OpenAI round-trip.
    let preserve_responses_response =
        should_preserve_responses_response(provider.protocol, openai_passthrough_body.as_ref());
    let (mut openai_request_value, stream_flag) = if let Some(mut body) = openai_passthrough_body {
        // Swap model name to the backend's expected value.
        if let Some(obj) = body.as_object_mut() {
            obj.insert(
                "model".to_string(),
                serde_json::Value::String(model_name.to_string()),
            );
        }
        let stream = body
            .get("stream")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        trace!(tier = tier_name, model = model_name, url = %url, "OpenAI passthrough: sending original body directly");
        (body, stream)
    } else {
        // Legacy path: translate through Anthropic intermediate format.
        trace!(tier = tier_name, model = model_name, url = %url, "dispatching OpenAI-compatible upstream request");

        // Deserialize back to AnthropicRequest for translation.
        let request: AnthropicRequest = serde_json::from_value(transformed_request.clone())
            .map_err(|e| TryRequestError::Other(e.into()))?;

        // Translate Anthropic request to OpenAI format.
        let openai_request = translate_request_anthropic_to_openai(&request, model_name);
        let stream = request.stream.unwrap_or(false);
        let value =
            serde_json::to_value(&openai_request).map_err(|e| TryRequestError::Other(e.into()))?;
        (value, stream)
    };
    if let Some(messages) = openai_request_value
        .get_mut("messages")
        .and_then(|messages| messages.as_array_mut())
    {
        for message in messages {
            if let Some(message_obj) = message.as_object_mut() {
                // `reasoning_blocks` is an internal round-trip carrier. OpenAI
                // and Responses providers receive their native reasoning items
                // or fields, not CCR's Anthropic-signature compatibility shape.
                message_obj.remove("reasoning_blocks");
            }
        }
    }
    if provider.protocol != ProviderProtocol::Responses {
        if let Some(object) = openai_request_value.as_object_mut() {
            object.remove(super::RESPONSES_REQUEST_PASSTHROUGH_KEY);
        }
    }
    let (mut request_value, stream_flag) = if provider.protocol == ProviderProtocol::Responses {
        (
            openai_chat_request_to_responses(&openai_request_value, model_name)
                .map_err(TryRequestError::Other)?,
            false,
        )
    } else {
        (openai_request_value, stream_flag)
    };
    apply_provider_request_overrides(provider, &mut request_value)?;

    // Set up capture if enabled for this provider
    let capture_builder = if let Some(ref capture) = debug_capture {
        if capture.should_capture(&provider.name) {
            let mut builder = capture
                .builder(&provider.name, tier_name)
                .model(model_name)
                .url(&url)
                .request_body(request_value.clone())
                .streaming(stream_flag);
            if capture.headers_enabled() {
                builder = builder.request_headers(sanitized_capture_headers(&headers));
            }
            Some(builder.start())
        } else {
            None
        }
    } else {
        None
    };

    let resp = config
        .http_client()
        .post(&url)
        .headers(headers)
        .json(&request_value)
        .send()
        .await;

    // Handle connection errors with capture
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            // Record capture on connection failure
            if let (Some(builder), Some(capture)) = (capture_builder, debug_capture) {
                let interaction = builder.complete_with_error(e.to_string());
                if let Err(capture_err) = capture.record(interaction).await {
                    warn!("Failed to record debug capture: {}", capture_err);
                }
            }
            return Err(TryRequestError::Other(e.into()));
        }
    };

    if !resp.status().is_success() {
        let status = resp.status();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .map(std::time::Duration::from_secs);
        let captured_headers = debug_capture
            .as_ref()
            .filter(|capture| capture.headers_enabled())
            .map(|_| sanitized_capture_headers(resp.headers()));
        let body = match resp.text().await {
            Ok(body) => body,
            Err(error) => {
                persist_debug_capture(
                    debug_capture.as_ref(),
                    capture_builder,
                    status.as_u16(),
                    "",
                    captured_headers,
                    Some(error.to_string()),
                )
                .await;
                // Classify by the saved status even when the error body is
                // unreadable: a 401-404 with a failed body read is still a
                // deterministic rejection, not a retryable transport error.
                return Err(provider_upstream_error(
                    status,
                    &url,
                    &format!("<error body unreadable: {error}>"),
                    provider,
                ));
            }
        };
        let provider_error = format!("Provider returned {status} from {url}");
        persist_debug_capture(
            debug_capture.as_ref(),
            capture_builder,
            status.as_u16(),
            &body,
            captured_headers,
            Some(provider_error),
        )
        .await;

        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            record_rate_limit_hit(ratelimit_key);
            ratelimit_tracker.record_429(ratelimit_key, retry_after);
            record_rate_limit_backoff(ratelimit_key);

            return Err(TryRequestError::RateLimited(retry_after));
        }

        return Err(provider_upstream_error(status, &url, &body, provider));
    }

    // Handle streaming vs non-streaming.
    if stream_flag {
        // For streaming, we need to translate OpenAI SSE events to Anthropic SSE.
        let rate_limit_info = extract_rate_limit_headers(&resp);
        let resp_status = resp.status().as_u16();
        let captured_headers = debug_capture
            .as_ref()
            .filter(|capture| capture.headers_enabled())
            .map(|_| sanitized_capture_headers(resp.headers()));

        // Peek at first chunk to detect errors embedded in 200 streams.
        let byte_stream = match check_stream_for_embedded_error(
            resp,
            tier_name,
            stream_first_event_timeout,
        )
        .await
        {
            Ok(stream) => stream,
            Err(error) => {
                persist_debug_capture(
                    debug_capture.as_ref(),
                    capture_builder,
                    resp_status,
                    "",
                    captured_headers,
                    Some(error.to_string()),
                )
                .await;
                return Err(error);
            }
        };

        let ctx = StreamVerifyCtx {
            tier_name: tier_name.to_string(),
            served_model: model_name.to_string(),
            ratelimit_key: ratelimit_key.to_string(),
            ratelimit_generation,
            local_estimate,
            ratelimit_tracker: Some(ratelimit_tracker.clone()),
            admission_permit: Some(admission_permit),
            rate_limit_info: Some(rate_limit_info),
            stream_start: std::time::Instant::now(),
            stream_idle_timeout,
            pricing: provider.pricing_for_model(model_name).copied(),
        };
        Ok(stream_response_translated(
            byte_stream,
            config.sse_buffer_size(),
            Some(ctx),
            model_name,
            chain,
        )
        .await)
    } else {
        // Extract rate limit headers for non-streaming.
        let rate_limit_info = extract_rate_limit_headers(&resp);

        // For non-streaming, translate the full response.
        let resp_status = resp.status().as_u16();
        let captured_headers = debug_capture
            .as_ref()
            .filter(|capture| capture.headers_enabled())
            .map(|_| sanitized_capture_headers(resp.headers()));
        let raw_body = resp
            .bytes()
            .await
            .map_err(|e| TryRequestError::Other(e.into()))?;
        let body = normalize_openai_response_body(raw_body.clone());

        // Check for embedded error in 200 body BEFORE recording success,
        // otherwise a failed request corrupts tier rate-limit state.
        if !preserve_responses_response {
            if let Err(error) = check_body_for_embedded_error(&body, tier_name) {
                let body_str = String::from_utf8_lossy(&raw_body);
                persist_debug_capture(
                    debug_capture.as_ref(),
                    capture_builder,
                    resp_status,
                    &body_str,
                    captured_headers,
                    Some(error.to_string()),
                )
                .await;
                return Err(error);
            }
        }

        let mut trusted_responses_response = None;
        let body_result = if provider.protocol == ProviderProtocol::Responses {
            serde_json::from_slice::<serde_json::Value>(&body)
                .map_err(|error| TryRequestError::Other(error.into()))
                .and_then(|response_value| {
                    let converted = responses_response_to_openai_chat(
                        &response_value,
                        model_name,
                        preserve_responses_response,
                    )
                    .map_err(TryRequestError::Other)?;
                    if preserve_responses_response {
                        trusted_responses_response = Some(response_value);
                    }
                    Ok(converted)
                })
                .and_then(|openai_value| {
                    serde_json::to_vec(&openai_value)
                        .map(bytes::Bytes::from)
                        .map_err(|error| TryRequestError::Other(error.into()))
                })
        } else {
            Ok(body)
        };
        let body = match body_result {
            Ok(body) => body,
            Err(error) => {
                let body_str = String::from_utf8_lossy(&raw_body);
                persist_debug_capture(
                    debug_capture.as_ref(),
                    capture_builder,
                    resp_status,
                    &body_str,
                    captured_headers,
                    Some(error.to_string()),
                )
                .await;
                return Err(error);
            }
        };

        let body_str = String::from_utf8_lossy(&raw_body);

        // Record capture for the raw non-streaming response.
        if let (Some(builder), Some(capture)) = (capture_builder, debug_capture.clone()) {
            let interaction = builder.complete(resp_status, &body_str, captured_headers, None);
            if let Err(capture_err) = capture.record(interaction).await {
                warn!("Failed to record debug capture: {}", capture_err);
            }
        }

        ratelimit_tracker.record_success_if_current(
            ratelimit_key,
            ratelimit_generation,
            rate_limit_info.0,
            rate_limit_info.1,
        );
        admission_permit.record_success();

        // Try to parse as OpenAI response and translate.
        if let Ok(openai_resp) = serde_json::from_slice::<OpenAIResponse>(&body) {
            // Record usage from the response.
            if let Some(ref usage) = openai_resp.usage {
                let cache_read_tokens = usage
                    .prompt_tokens_details
                    .as_ref()
                    .and_then(|details| details.get("cached_tokens"))
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_default();
                let reasoning_tokens = crate::router::usage_metrics::openai_reasoning_tokens(usage);
                record_usage(
                    tier_name,
                    usage.prompt_tokens,
                    usage.completion_tokens,
                    cache_read_tokens,
                    0,
                    Some(model_name),
                    reasoning_tokens,
                );
                verify_token_usage(tier_name, local_estimate, usage.prompt_tokens);
                if let Some(cost) = provider.pricing_for_model(model_name).and_then(|p| {
                    // OpenAI-style prompt_tokens already include the cached
                    // share; bill that share at the cached rate when one is
                    // configured (zero otherwise, keeping a lower bound).
                    p.estimate_request_cost_usd_with_cache(
                        usage.prompt_tokens.saturating_sub(cache_read_tokens),
                        cache_read_tokens,
                        0,
                        usage.completion_tokens,
                    )
                }) {
                    record_cost(tier_name, cost);
                }
            }

            // Translate to Anthropic format.
            let mut anthropic_resp =
                translate_response_openai_to_anthropic(openai_resp, model_name);
            if render_refusal_as_anthropic_text {
                let refusal = anthropic_resp.refusal.take();
                if anthropic_resp.content.is_empty() {
                    if let Some(refusal) = refusal {
                        anthropic_resp
                            .content
                            .push(AnthropicContentBlock::Text { text: refusal });
                    }
                }
            }

            // Apply response transformers if chain is not empty.
            let fail_mode_plugin = chain.fail_mode_plugin();
            let final_resp = if chain.is_empty() {
                anthropic_resp
            } else {
                let resp_value = serde_json::to_value(&anthropic_resp)
                    .map_err(|e| TryRequestError::Other(e.into()))?;
                let transformed = apply_response_offloaded(chain, resp_value).await?;
                match serde_json::from_value::<AnthropicResponse>(transformed) {
                    Ok(response) => response,
                    Err(error) => {
                        if let Some(plugin) = fail_mode_plugin {
                            // A fail-mode transform produced output that is not
                            // a valid Anthropic response. Returning the
                            // original would send the untransformed payload,
                            // which is exactly what fail mode forbids.
                            return Err(TryRequestError::PluginRejected(
                                anyhow::Error::new(crate::transformer::PluginStageError {
                                    plugin,
                                    message: format!(
                                        "fail-mode transformer produced a response that is not a valid Anthropic response: {error}"
                                    ),
                                }),
                            ));
                        }
                        warn!(
                            %error,
                            "transformed response is not a valid Anthropic response; returning the original"
                        );
                        anthropic_resp
                    }
                }
            };

            let response_body =
                serde_json::to_vec(&final_resp).map_err(|e| TryRequestError::Other(e.into()))?;

            let mut response = (
                StatusCode::OK,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                response_body,
            )
                .into_response();
            if let Some(trusted_response) = trusted_responses_response {
                response
                    .extensions_mut()
                    .insert(super::TrustedResponsesResponse(trusted_response));
            }
            insert_ccr_tier_header(&mut response, tier_name);
            return Ok(response);
        }

        // Fallback: pass through original response if translation fails.
        let mut response = (StatusCode::OK, body).into_response();
        insert_ccr_tier_header(&mut response, tier_name);
        Ok(response)
    }
}

pub(super) async fn try_request_via_anthropic_protocol(
    config: &Config,
    provider: &crate::config::Provider,
    args: TryRequestProtocolArgs<'_>,
) -> Result<Response, TryRequestError> {
    let TryRequestProtocolArgs {
        transformed_request,
        model_name,
        tier_name,
        ratelimit_key,
        local_estimate,
        stream_first_event_timeout,
        stream_idle_timeout,
        ratelimit_tracker,
        admission_permit,
        chain,
        debug_capture,
        openai_passthrough_body: _, // not used for Anthropic protocol
        render_refusal_as_anthropic_text: _,
    } = args;

    // Snapshot the route's 429 generation before dispatch so a later success
    // cannot clear a backoff recorded by an overlapping request's 429.
    let ratelimit_generation = ratelimit_tracker.generation(ratelimit_key);

    let url = provider_anthropic_messages_url(provider);
    let headers = build_anthropic_headers(provider)?;

    trace!(tier = tier_name, model = model_name, url = %url, "dispatching Anthropic-compatible upstream request");

    let request: AnthropicRequest = serde_json::from_value(transformed_request.clone())
        .map_err(|e| TryRequestError::Other(e.into()))?;

    let needs_normalization = request
        .messages
        .iter()
        .any(|message| message.role == "tool");

    // Only canonicalize when OpenAI-style tool result messages are present.
    // Native Anthropic payloads should skip this round-trip to preserve
    // provider-specific content blocks (e.g., cache_control, thinking blocks).
    let mut normalized_request_value = if needs_normalization {
        let openai_request = translate_request_anthropic_to_openai(&request, model_name);
        let openai_request_value =
            serde_json::to_value(openai_request).map_err(|e| TryRequestError::Other(e.into()))?;
        OpenAiToAnthropicTransformer
            .transform_request(openai_request_value)
            .map_err(TryRequestError::Other)?
    } else {
        transformed_request
    };

    if let Some(obj) = normalized_request_value.as_object_mut() {
        // The tool-message round trip normalizes messages, not request controls.
        // Its OpenAI intermediate cannot represent native budgets/output format.
        // Discard synthetic model defaults and translated controls before
        // restoring only those supplied on the original Anthropic request.
        obj.remove("reasoning_effort");
        obj.remove("thinking");
        obj.remove("output_config");
        if let Some(thinking) = request.thinking {
            obj.insert("thinking".to_string(), thinking);
        }
        if let Some(output_config) = request.output_config {
            obj.insert("output_config".to_string(), output_config);
        }
        obj.insert(
            "model".to_string(),
            serde_json::Value::String(model_name.to_string()),
        );
    }

    let request: AnthropicRequest = serde_json::from_value(normalized_request_value.clone())
        .map_err(|e| TryRequestError::Other(e.into()))?;

    // Set up capture if enabled for this provider
    let capture_builder = if let Some(ref capture) = debug_capture {
        if capture.should_capture(&provider.name) {
            let mut builder = capture
                .builder(&provider.name, tier_name)
                .model(model_name)
                .url(&url)
                .request_body(normalized_request_value)
                .streaming(request.stream.unwrap_or(false));
            if capture.headers_enabled() {
                builder = builder.request_headers(sanitized_capture_headers(&headers));
            }
            Some(builder.start())
        } else {
            None
        }
    } else {
        None
    };

    let resp = config
        .http_client()
        .post(&url)
        .headers(headers)
        .json(&request)
        .send()
        .await;

    // Handle connection errors with capture
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            // Record capture on connection failure
            if let (Some(builder), Some(capture)) = (capture_builder, debug_capture) {
                let interaction = builder.complete_with_error(e.to_string());
                if let Err(capture_err) = capture.record(interaction).await {
                    warn!("Failed to record debug capture: {}", capture_err);
                }
            }
            return Err(TryRequestError::Other(e.into()));
        }
    };

    if !resp.status().is_success() {
        let status = resp.status();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .map(std::time::Duration::from_secs);
        let captured_headers = debug_capture
            .as_ref()
            .filter(|capture| capture.headers_enabled())
            .map(|_| sanitized_capture_headers(resp.headers()));
        let body = match resp.text().await {
            Ok(body) => body,
            Err(error) => {
                persist_debug_capture(
                    debug_capture.as_ref(),
                    capture_builder,
                    status.as_u16(),
                    "",
                    captured_headers,
                    Some(error.to_string()),
                )
                .await;
                // Classify by the saved status even when the error body is
                // unreadable: a 401-404 with a failed body read is still a
                // deterministic rejection, not a retryable transport error.
                return Err(provider_upstream_error(
                    status,
                    &url,
                    &format!("<error body unreadable: {error}>"),
                    provider,
                ));
            }
        };
        let provider_error = format!("Provider returned {status} from {url}");
        persist_debug_capture(
            debug_capture.as_ref(),
            capture_builder,
            status.as_u16(),
            &body,
            captured_headers,
            Some(provider_error),
        )
        .await;

        // For 429 rate limit, pass through to let coordinator/client handle routing
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            record_rate_limit_hit(ratelimit_key);
            ratelimit_tracker.record_429(ratelimit_key, retry_after);
            record_rate_limit_backoff(ratelimit_key);

            return Err(TryRequestError::RateLimited(retry_after));
        }

        return Err(provider_upstream_error(status, &url, &body, provider));
    }

    if request.stream.unwrap_or(false) {
        // Use streaming token tracking for Anthropic protocol
        let rate_limit_info = extract_rate_limit_headers(&resp);
        let resp_status = resp.status().as_u16();
        let captured_headers = debug_capture
            .as_ref()
            .filter(|capture| capture.headers_enabled())
            .map(|_| sanitized_capture_headers(resp.headers()));

        // Peek at first chunk to detect errors embedded in 200 streams.
        let byte_stream = match check_stream_for_embedded_error(
            resp,
            tier_name,
            stream_first_event_timeout,
        )
        .await
        {
            Ok(stream) => stream,
            Err(error) => {
                persist_debug_capture(
                    debug_capture.as_ref(),
                    capture_builder,
                    resp_status,
                    "",
                    captured_headers,
                    Some(error.to_string()),
                )
                .await;
                return Err(error);
            }
        };

        let ctx = StreamVerifyCtx {
            tier_name: tier_name.to_string(),
            served_model: model_name.to_string(),
            ratelimit_key: ratelimit_key.to_string(),
            ratelimit_generation,
            local_estimate,
            ratelimit_tracker: Some(ratelimit_tracker.clone()),
            admission_permit: Some(admission_permit),
            rate_limit_info: Some(rate_limit_info),
            stream_start: std::time::Instant::now(),
            stream_idle_timeout,
            pricing: provider.pricing_for_model(model_name).copied(),
        };

        let mut response = stream_anthropic_response_with_tracking(
            byte_stream,
            config.sse_buffer_size(),
            ctx,
            chain,
        )
        .await;
        insert_ccr_tier_header(&mut response, tier_name);
        Ok(response)
    } else {
        let rate_limit_info = extract_rate_limit_headers(&resp);

        let resp_status = resp.status().as_u16();
        let status = reqwest_status_to_axum(resp.status());
        let captured_headers = debug_capture
            .as_ref()
            .filter(|capture| capture.headers_enabled())
            .map(|_| sanitized_capture_headers(resp.headers()));
        let body = resp
            .bytes()
            .await
            .map_err(|e| TryRequestError::Other(e.into()))?;

        // Check for embedded error before recording success.
        if let Err(error) = check_body_for_embedded_error(&body, tier_name) {
            let body_str = String::from_utf8_lossy(&body);
            persist_debug_capture(
                debug_capture.as_ref(),
                capture_builder,
                resp_status,
                &body_str,
                captured_headers,
                Some(error.to_string()),
            )
            .await;
            return Err(error);
        }

        ratelimit_tracker.record_success_if_current(
            ratelimit_key,
            ratelimit_generation,
            rate_limit_info.0,
            rate_limit_info.1,
        );
        admission_permit.record_success();

        let body_str = String::from_utf8_lossy(&body);

        // Record capture for non-streaming Anthropic response
        if let (Some(builder), Some(capture)) = (capture_builder, debug_capture.clone()) {
            let interaction = builder.complete(resp_status, &body_str, captured_headers, None);
            if let Err(capture_err) = capture.record(interaction).await {
                warn!("Failed to record debug capture: {}", capture_err);
            }
        }

        let fail_mode_plugin = chain.fail_mode_plugin();
        let transformed_response_value = match serde_json::from_slice::<serde_json::Value>(&body) {
            Ok(response_value) if !chain.is_empty() => {
                Some(apply_response_offloaded(chain, response_value).await?)
            }
            Ok(response_value) => Some(response_value),
            Err(_) => None,
        };

        if let Some(response_value) = transformed_response_value {
            let anthropic_resp = match serde_json::from_value::<AnthropicResponse>(response_value) {
                Ok(response) => response,
                Err(error) => {
                    if let Some(plugin) = fail_mode_plugin {
                        // A fail-mode transform produced output that is not a
                        // valid Anthropic response. Returning the original
                        // body would send the untransformed payload.
                        return Err(TryRequestError::PluginRejected(
                            anyhow::Error::new(crate::transformer::PluginStageError {
                                plugin,
                                message: format!(
                                    "fail-mode transformer produced a response that is not a valid Anthropic response: {error}"
                                ),
                            }),
                        ));
                    }
                    warn!(
                        %error,
                        "transformed response is not a valid Anthropic response; returning the original"
                    );
                    let mut response = (
                        status,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        body,
                    )
                        .into_response();
                    insert_ccr_tier_header(&mut response, tier_name);
                    return Ok(response);
                }
            };
            // Anthropic-style usage reports the uncached prompt slice in
            // input_tokens with cache reads and writes as separate fields.
            // Account the full prompt volume and keep the cache splits for
            // reporting and discounted cost estimation.
            let cache_read_tokens = anthropic_resp.usage.cache_read_input_tokens.unwrap_or(0);
            let cache_creation_tokens = anthropic_resp
                .usage
                .cache_creation_input_tokens
                .unwrap_or(0);
            let raw_prompt_tokens = anthropic_resp
                .usage
                .input_tokens
                .saturating_add(cache_read_tokens)
                .saturating_add(cache_creation_tokens);

            // Estimate tokens when provider returns zeros (common for some Anthropic-compatible APIs)
            let mut input_tokens = raw_prompt_tokens;
            let mut output_tokens = anthropic_resp.usage.output_tokens;

            // Use pre-request estimate for input if provider returned 0
            if input_tokens == 0 && local_estimate > 0 {
                input_tokens = local_estimate;
                warn!(
                    tier = tier_name,
                    "Provider returned 0 input_tokens, using pre-request estimate: {}",
                    input_tokens
                );
            }

            // Estimate output tokens from response content if provider returned 0
            if output_tokens == 0 {
                let content_len: usize = anthropic_resp
                    .content
                    .iter()
                    .map(|block| match block {
                        AnthropicContentBlock::Text { text } => text.len(),
                        AnthropicContentBlock::Thinking { thinking, .. } => thinking.len(),
                        AnthropicContentBlock::RedactedThinking { data } => data.len(),
                        AnthropicContentBlock::ToolUse { input, .. } => input.to_string().len(),
                    })
                    .sum();
                if content_len > 0 {
                    output_tokens = (content_len / 4).max(1) as u64;
                    warn!(
                        tier = tier_name,
                        "Provider returned 0 output_tokens, estimated: {} (from {} chars)",
                        output_tokens,
                        content_len
                    );
                }
            }

            record_usage(
                tier_name,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_creation_tokens,
                Some(model_name),
                anthropic_resp.usage.reasoning_tokens.unwrap_or(0),
            );
            // Drift verification receives the raw upstream prompt volume: when
            // the provider omitted usage there is nothing to compare, and the
            // substituted estimate would record a false 0% drift sample.
            verify_token_usage(tier_name, local_estimate, raw_prompt_tokens);
            if let Some(cost) = provider.pricing_for_model(model_name).and_then(|p| {
                p.estimate_request_cost_usd_with_cache(
                    input_tokens
                        .saturating_sub(cache_read_tokens)
                        .saturating_sub(cache_creation_tokens),
                    cache_read_tokens,
                    cache_creation_tokens,
                    output_tokens,
                )
            }) {
                record_cost(tier_name, cost);
            }

            let response_body = serde_json::to_vec(&anthropic_resp)
                .map_err(|e| TryRequestError::Other(e.into()))?;
            let mut response = (
                StatusCode::OK,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                response_body,
            )
                .into_response();
            insert_ccr_tier_header(&mut response, tier_name);
            return Ok(response);
        }

        let mut response = (status, body).into_response();
        insert_ccr_tier_header(&mut response, tier_name);
        Ok(response)
    }
}

#[cfg(test)]
#[path = "dispatch_model_map_tests.rs"]
mod dispatch_model_map_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Provider;

    mod endpoint_tests;

    fn anthropic_provider(auth_header: Option<&str>) -> Provider {
        let mut value = serde_json::json!({
            "name": "test-anthropic",
            "api_base_url": "https://api.example.test/anthropic/v1",
            "api_key": "ak-test",
            "models": ["model-v1"],
            "protocol": "anthropic"
        });
        if let Some(header) = auth_header {
            value["auth_header"] = serde_json::Value::String(header.to_string());
        }
        serde_json::from_value(value).expect("provider config should parse")
    }

    #[test]
    fn anthropic_headers_default_to_x_api_key() {
        let headers = build_anthropic_headers(&anthropic_provider(None)).unwrap();

        assert_eq!(headers.get("x-api-key").unwrap(), "ak-test");
        assert!(headers.get("authorization").is_none());
    }

    #[test]
    fn anthropic_headers_can_use_bearer_authorization() {
        let headers = build_anthropic_headers(&anthropic_provider(Some("authorization"))).unwrap();

        assert_eq!(headers.get("authorization").unwrap(), "Bearer ak-test");
        assert!(headers.get("x-api-key").is_none());
    }

    #[test]
    fn plugin_stage_errors_are_request_fatal() {
        let plugin_error =
            map_transform_error(anyhow::Error::new(crate::transformer::PluginStageError {
                plugin: "redact-pii".to_string(),
                message: "plugin 'redact-pii': request stage timed out".to_string(),
            }));
        assert!(matches!(plugin_error, TryRequestError::PluginRejected(_)));

        let other = map_transform_error(anyhow::anyhow!("serialize failed"));
        assert!(matches!(other, TryRequestError::Other(_)));
    }

    struct SlowTransformer {
        running: Arc<std::sync::atomic::AtomicBool>,
        started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl Transformer for SlowTransformer {
        fn name(&self) -> &str {
            "slow"
        }

        fn transform_request(
            &self,
            request: serde_json::Value,
        ) -> anyhow::Result<serde_json::Value> {
            self.running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if let Ok(mut guard) = self.started.lock() {
                if let Some(sender) = guard.take() {
                    let _ = sender.send(());
                }
            }
            // Block until the test releases the stage, so the assertion below
            // cannot race a fixed sleep on a loaded runner.
            if let Ok(mut guard) = self.release.lock() {
                if let Some(receiver) = guard.take() {
                    let _ = receiver.recv();
                }
            }
            self.running
                .store(false, std::sync::atomic::Ordering::SeqCst);
            Ok(request)
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn plugin_stage_runs_off_the_async_worker() {
        let running = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let chain = TransformerChain::new().with_transformer(Arc::new(SlowTransformer {
            running: running.clone(),
            started: std::sync::Mutex::new(Some(started_tx)),
            release: std::sync::Mutex::new(Some(release_rx)),
        }));

        let task = tokio::spawn(apply_request_offloaded(
            chain,
            serde_json::json!({"model": "test"}),
        ));
        started_rx
            .await
            .expect("the stage must start on the blocking pool");
        assert!(
            running.load(std::sync::atomic::Ordering::SeqCst),
            "the async worker must be free while the plugin stage blocks"
        );
        release_tx.send(()).unwrap();
        task.await.unwrap().unwrap();
        assert!(!running.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn provider_reasoning_effort_override_is_forced() {
        let provider: Provider = serde_json::from_value(serde_json::json!({
            "name": "upstage",
            "api_base_url": "https://api.upstage.ai/v1",
            "api_key": "up-test",
            "models": ["solar-pro4"],
            "force_reasoning_effort": "max"
        }))
        .unwrap();
        let mut request = serde_json::json!({"reasoning_effort": "low"});

        apply_provider_request_overrides(&provider, &mut request).unwrap();

        assert_eq!(request["reasoning_effort"], "max");
    }

    #[test]
    fn minimax_m3_family_is_canonicalized_before_dispatch() {
        let minimax: Provider = serde_json::from_value(serde_json::json!({
            "name": "Minimax",
            "api_base_url": "https://api.minimax.example/v1",
            "api_key": "test",
            "models": ["MiniMax-M3"]
        }))
        .unwrap();
        let other: Provider = serde_json::from_value(serde_json::json!({
            "name": "other",
            "api_base_url": "https://api.other.example/v1",
            "api_key": "test",
            "models": ["MiniMax-M3"]
        }))
        .unwrap();
        // config.example.json ships this provider name for the MiniMax
        // Anthropic endpoint; it must canonicalize too.
        let aliased: Provider = serde_json::from_value(serde_json::json!({
            "name": "minimax-anthropic",
            "api_base_url": "https://api.minimax.io/anthropic/v1",
            "api_key": "test",
            "models": ["MiniMax-M3.1-Flash"]
        }))
        .unwrap();
        // An unrelated name that points at a MiniMax host also canonicalizes.
        let by_url: Provider = serde_json::from_value(serde_json::json!({
            "name": "personal-coding",
            "api_base_url": "https://api.minimax.io/anthropic/v1",
            "api_key": "test",
            "models": ["MiniMax-M3"]
        }))
        .unwrap();

        assert_eq!(
            canonical_model_name(&minimax, "MiniMax-M3"),
            "MiniMax-M3.1-Flash"
        );
        assert_eq!(
            canonical_model_name(&minimax, "minimax-m3.1-flash"),
            "MiniMax-M3.1-Flash"
        );
        assert_eq!(canonical_model_name(&other, "MiniMax-M3"), "MiniMax-M3");
        assert_eq!(
            canonical_model_name(&aliased, "MiniMax-M3.1-Flash"),
            "MiniMax-M3.1-Flash"
        );
        assert_eq!(
            canonical_model_name(&by_url, "MiniMax-M3"),
            "MiniMax-M3.1-Flash"
        );
        assert_eq!(
            canonical_model_name(&minimax, "MiniMax-M3.1-Flash-Preview"),
            "MiniMax-M3.1-Flash"
        );
        assert_eq!(
            canonical_model_name(&minimax, "MiniMax-M2.7"),
            "MiniMax-M2.7"
        );
    }

    #[test]
    fn minimax_alias_route_still_resolves_model_keyed_transformers() {
        // Canonicalization must not break configuration lookups: an alias route
        // must still find per-model transformers keyed by the requested name.
        let provider: Provider = serde_json::from_value(serde_json::json!({
            "name": "minimax",
            "api_base_url": "https://api.minimax.example/anthropic/v1",
            "api_key": "test",
            "models": ["MiniMax-M3"],
            "transformer": {
                "use": [],
                "MiniMax-M3": {"use": ["minimax"]}
            }
        }))
        .unwrap();

        assert!(provider
            .model_transformers("MiniMax-M3")
            .is_some_and(|entries| !entries.is_empty()));
        assert!(provider
            .model_transformers("MiniMax-M3.1-Flash-Preview")
            .is_none());
    }

    #[test]
    fn minimax_alias_route_still_resolves_model_pricing() {
        // Pricing keyed by the canonical ID must still apply to an alias route.
        let provider: Provider = serde_json::from_value(serde_json::json!({
            "name": "minimax",
            "api_base_url": "https://api.minimax.example/anthropic/v1",
            "api_key": "test",
            "models": ["MiniMax-M3.1-Flash"],
            "model_pricing": {
                "MiniMax-M3.1-Flash": {
                    "input_per_million_tokens": 1.0,
                    "output_per_million_tokens": 2.0
                }
            }
        }))
        .unwrap();

        assert_eq!(
            provider
                .pricing_for_model("MiniMax-M3")
                .map(|p| p.input_per_million_tokens),
            Some(1.0)
        );

        // Pricing resolution must use the same MiniMax provider predicate as
        // dispatch canonicalization, so the shipped `minimax-anthropic` name
        // resolves identically instead of falling back to provider defaults.
        let aliased: Provider = serde_json::from_value(serde_json::json!({
            "name": "minimax-anthropic",
            "api_base_url": "https://api.minimax.io/anthropic/v1",
            "api_key": "test",
            "models": ["MiniMax-M3"],
            "model_pricing": {
                "MiniMax-M3.1-Flash": {
                    "input_per_million_tokens": 3.0,
                    "output_per_million_tokens": 6.0
                }
            }
        }))
        .unwrap();
        assert_eq!(
            aliased
                .pricing_for_model("MiniMax-M3")
                .map(|p| p.input_per_million_tokens),
            Some(3.0)
        );

        // A non-MiniMax provider must not pick up MiniMax canonical pricing.
        let unrelated: Provider = serde_json::from_value(serde_json::json!({
            "name": "other",
            "api_base_url": "https://api.other.example/v1",
            "api_key": "test",
            "models": ["MiniMax-M3"],
            "pricing": {"input_per_million_tokens": 9.0, "output_per_million_tokens": 9.0}
        }))
        .unwrap();
        assert_eq!(
            unrelated
                .pricing_for_model("MiniMax-M3")
                .map(|p| p.input_per_million_tokens),
            Some(9.0)
        );
    }

    #[test]
    fn provider_reasoning_effort_override_rejects_non_openai_protocol() {
        let provider: Provider = serde_json::from_value(serde_json::json!({
            "name": "test-responses",
            "api_base_url": "https://api.example.test/v1",
            "api_key": "test",
            "models": ["model"],
            "protocol": "responses",
            "force_reasoning_effort": "max"
        }))
        .unwrap();
        let mut request = serde_json::json!({});

        let error = apply_provider_request_overrides(&provider, &mut request).unwrap_err();
        assert!(error.to_string().contains("requires protocol 'openai'"));
    }

    fn upstream_test_provider() -> Provider {
        serde_json::from_value(serde_json::json!({
            "name": "upstream",
            "api_base_url": "https://api.example.test/v1",
            "api_key": "test",
            "models": ["model"]
        }))
        .expect("provider config should parse")
    }

    fn assert_rejection(status: u16, body: &str) -> u16 {
        let error = provider_upstream_error(
            reqwest::StatusCode::from_u16(status).unwrap(),
            "https://api.example.test/v1/messages",
            body,
            &upstream_test_provider(),
        );
        match error {
            TryRequestError::Rejected(code, _) => code,
            TryRequestError::Other(_) => panic!("expected deterministic rejection"),
            TryRequestError::RateLimited(_) => panic!("expected deterministic rejection"),
            TryRequestError::PluginRejected(_) => panic!("expected deterministic rejection"),
        }
    }

    fn assert_retryable(status: u16, body: &str) {
        let error = provider_upstream_error(
            reqwest::StatusCode::from_u16(status).unwrap(),
            "https://api.example.test/v1/messages",
            body,
            &upstream_test_provider(),
        );
        assert!(matches!(error, TryRequestError::Other(_)));
    }

    #[test]
    fn deterministic_validation_failures_are_rejected_once() {
        assert_eq!(
            assert_rejection(400, r#"{"error":"invalid tool result"}"#),
            400
        );
        assert_eq!(
            assert_rejection(422, r#"{"error":"thinking is invalid"}"#),
            422
        );
    }

    #[test]
    fn context_window_rejections_remain_steerable() {
        assert_retryable(400, r#"{"error":"prompt is too long"}"#);
        assert_retryable(
            422,
            r#"{"error":"This model has a maximum context length of 100 tokens"}"#,
        );
    }

    #[test]
    fn hostile_reset_timestamp_does_not_panic_dispatch() {
        assert_eq!(reset_at_from_unix_timestamp(u64::MAX), None);
    }

    #[test]
    fn debug_capture_headers_are_bounded_and_redacted() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static("Bearer secret"),
        );
        headers.insert(
            reqwest::header::HeaderName::from_static("x-api-key"),
            reqwest::header::HeaderValue::from_static("also-secret"),
        );
        headers.insert(
            reqwest::header::HeaderName::from_static("x-request-id"),
            reqwest::header::HeaderValue::from_static("request-123"),
        );

        let captured = sanitized_capture_headers(&headers);

        assert_eq!(captured["authorization"], "[REDACTED]");
        assert_eq!(captured["x-api-key"], "[REDACTED]");
        assert_eq!(captured["x-request-id"], "request-123");
    }

    #[test]
    fn openai_success_envelope_is_unwrapped() {
        let body = bytes::Bytes::from(
            serde_json::to_vec(&serde_json::json!({
                "success": true,
                "data": {
                    "id": "chatcmpl-wrapped",
                    "choices": [{"message": {"role": "assistant", "content": "ok"}}]
                }
            }))
            .unwrap(),
        );

        let normalized = normalize_openai_response_body(body);
        let payload: serde_json::Value = serde_json::from_slice(&normalized).unwrap();

        assert_eq!(payload["id"], "chatcmpl-wrapped");
        assert!(payload.get("success").is_none());
        assert_eq!(payload["choices"][0]["message"]["content"], "ok");
    }

    #[test]
    fn unrelated_success_envelope_is_preserved() {
        let body = bytes::Bytes::from_static(br#"{"success":true,"data":{"value":1}}"#);

        assert_eq!(normalize_openai_response_body(body.clone()), body);
    }

    #[test]
    fn every_non_null_error_value_is_an_embedded_error() {
        for body in [
            br#"{"error":"rate limited","output":[]}"#.as_slice(),
            br#"{"error":[],"output":[]}"#.as_slice(),
        ] {
            assert!(check_body_for_embedded_error(body, "test-tier").is_err());
            assert!(embedded_stream_error(std::str::from_utf8(body).unwrap()).is_some());
        }
        let null_error = br#"{"error":null,"output":[]}"#;
        assert!(check_body_for_embedded_error(null_error, "test-tier").is_ok());
        assert!(embedded_stream_error(std::str::from_utf8(null_error).unwrap()).is_none());
    }

    #[test]
    fn native_response_preservation_requires_responses_provider() {
        let mut body = serde_json::json!({});
        body[super::super::RESPONSES_REQUEST_PASSTHROUGH_KEY] =
            serde_json::json!({"input": "test"});

        assert!(should_preserve_responses_response(
            ProviderProtocol::Responses,
            Some(&body)
        ));
        assert!(!should_preserve_responses_response(
            ProviderProtocol::Openai,
            Some(&body)
        ));
        assert!(!should_preserve_responses_response(
            ProviderProtocol::Anthropic,
            Some(&body)
        ));
    }

    #[test]
    fn responses_success_and_error_envelopes_are_unwrapped() {
        for body in [
            bytes::Bytes::from_static(br#"{"success":true,"data":{"id":"resp_1","output":[]}}"#),
            bytes::Bytes::from_static(
                br#"{"success":true,"data":{"error":{"message":"bad request"}}}"#,
            ),
            bytes::Bytes::from_static(br#"{"success":true,"data":{"error":"rate limited"}}"#),
        ] {
            let normalized = normalize_openai_response_body(body);
            let payload: serde_json::Value = serde_json::from_slice(&normalized).unwrap();
            assert!(payload.get("success").is_none());
            assert!(payload.get("output").is_some() || payload.get("error").is_some());
        }
    }
}
