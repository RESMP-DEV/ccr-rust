// SPDX-License-Identifier: AGPL-3.0-or-later
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;
use tracing::{trace, warn};

use super::responses_protocol::responses_response_to_openai_chat;
use super::streaming::{stream_anthropic_response_with_tracking, stream_response_translated};
use super::translate_response::{build_transformer_chain, translate_response_openai_to_anthropic};
use super::types::*;
use crate::circuit_breaker::{CircuitAttempt, CircuitFailureKind};
use crate::config::{Config, ProviderProtocol};
use crate::debug_capture::{CaptureBuilder, DebugCapture};
use crate::metrics::{
    record_cost, record_rate_limit_backoff, record_rate_limit_hit, record_usage, verify_token_usage,
};
use crate::ratelimit::RateLimitTracker;
use crate::sse::StreamVerifyCtx;
use crate::transform::minimax::{is_m3_model, is_minimax_provider_name, MINIMAX_M3_1_FLASH};
use crate::transformer::{TransformerChain, TransformerRegistry};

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

#[cfg(test)]
use super::precommit::embedded_stream_error;
use super::precommit::{
    check_body_for_embedded_error as check_body_for_embedded_error_with_tracker,
    is_context_window_rejection, peek_until_semantic_commit,
};

#[cfg(test)]
fn check_body_for_embedded_error(body: &[u8], tier_name: &str) -> Result<(), TryRequestError> {
    check_body_for_embedded_error_with_tracker(body, tier_name, None)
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
    pub(super) passthrough: &'a super::InboundPassthrough,
    pub(super) effective_stream: bool,
    pub(super) tier: &'a str,
    pub(super) tier_name: &'a str,
    pub(super) local_estimate: u64,
    pub(super) stream_first_event_timeout: Duration,
    pub(super) stream_idle_timeout: Duration,
    /// Remaining per-request deadline at attempt start, applied as a
    /// per-request reqwest timeout so a single attempt (streaming or not)
    /// cannot outlive the cascade deadline. None when no deadline is set.
    pub(super) attempt_timeout: Option<Duration>,
    pub(super) ratelimit_tracker: Arc<RateLimitTracker>,
    pub(super) circuit_attempt: CircuitAttempt,
    pub(super) thought_signatures: Arc<super::ThoughtSignatureCache>,
    pub(super) admission_permit: crate::admission::AdmissionPermit,
    pub(super) debug_capture: Option<Arc<DebugCapture>>,
    /// Render refusal-only Responses results as text for native Anthropic clients.
    pub(super) render_refusal_as_anthropic_text: bool,
    pub(super) workload: super::selection::RequestWorkload,
    pub(super) quota_tracker: Arc<crate::quota::QuotaTracker>,
    pub(super) attempt_index: usize,
    pub(super) is_hedge: bool,
    pub(super) active_requests: usize,
    pub(super) is_strict: bool,
    pub(super) compaction: super::compaction::CompactionKind,
}

/// Resolve the model id that goes on the wire for one provider.
///
/// A provider-level `modelMap` wins over every built-in rule: it is the
/// operator's explicit statement of which upstream model serves a requested
/// id, so a retired model name can be aliased onto its successor without
/// changing client pins.
///
/// Otherwise a MiniMax M3-family request is pinned to the official M3.1 Flash
/// ID, but only while that provider still lists the ID in `models`. MiniMax
/// originally returned the older M3 model for the shorter M3.1 alias. On
/// 2026-10-19 its catalog listed `MiniMax-M3.1-Flash` and both M3.1 IDs
/// self-reported distinctly. Canonicalize legacy M3 aliases and preview pins
/// to the official non-preview deployment only for a provider that still
/// serves it: once a provider drops M3.1 Flash from its model list, an
/// M3-family pin must never reach that upstream again, so it resolves to the
/// provider's first configured model, or to the requested name when the
/// provider lists no models at all.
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
        // An M3-family pin must never be served by M3.1 Flash through a
        // provider that no longer lists that ID in `models`.
        if provider
            .models
            .iter()
            .any(|configured| configured == MINIMAX_M3_1_FLASH)
        {
            Cow::Borrowed(MINIMAX_M3_1_FLASH)
        } else if let Some(first_configured) = provider.models.first() {
            Cow::Owned(first_configured.clone())
        } else {
            Cow::Borrowed(model_name)
        }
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

pub(super) struct SelectedAttempt<'a> {
    pub(super) result: Result<Response, TryRequestError>,
    pub(super) tier: String,
    pub(super) tier_name: String,
    pub(super) forced_non_streaming: bool,
    pub(super) timer: crate::routing::AttemptTimer<'a>,
    pub(super) hedge_launched: bool,
    pub(super) stream_deferred: bool,
}

impl<'a> SelectedAttempt<'a> {
    pub(super) fn with_hedge(mut self) -> Self {
        self.hedge_launched = true;
        self
    }
}

pub(super) fn forced_non_streaming(config: &Config, tier: &str) -> bool {
    config
        .resolve_provider(tier)
        .map(|provider| {
            provider.protocol == ProviderProtocol::Responses
                || (config.router().force_non_streaming && !provider.allow_streaming)
        })
        .unwrap_or(false)
}

pub(super) struct AttemptDispatchParams<'a, 'b> {
    pub(super) state: &'a AppState,
    pub(super) config: &'b Config,
    pub(super) registry: &'b TransformerRegistry,
    pub(super) request: &'b AnthropicRequest,
    pub(super) passthrough: &'b InboundPassthrough,
    pub(super) tier: &'b str,
    pub(super) tier_name: &'b str,
    pub(super) effective_stream: bool,
    pub(super) forced_non_streaming: bool,
    pub(super) local_estimate: u64,
    pub(super) stream_first_event_timeout: Duration,
    pub(super) stream_idle_timeout: Duration,
    pub(super) attempt_timeout: Option<Duration>,
    pub(super) admission_permit: crate::admission::AdmissionPermit,
    pub(super) frontend: crate::frontend::FrontendType,
    pub(super) telemetry_frontend: crate::frontend::FrontendType,
    pub(super) sticky_key: Option<&'b str>,
    pub(super) circuit_attempt: CircuitAttempt,
    pub(super) workload: super::selection::RequestWorkload,
    pub(super) attempt_index: usize,
    pub(super) is_hedge: bool,
    pub(super) is_strict: bool,
    pub(super) compaction: super::compaction::CompactionKind,
}

pub(super) async fn dispatch_attempt<'a, 'b>(
    params: AttemptDispatchParams<'a, 'b>,
) -> SelectedAttempt<'a> {
    let timer = crate::routing::AttemptTimer::start(&params.state.ewma_tracker, params.tier_name);
    let hook = params.effective_stream.then(|| {
        build_stream_completion_hook(
            params.state,
            params.config,
            params.tier,
            params.tier_name,
            params.sticky_key,
            params.telemetry_frontend,
        )
    });
    let (result, stream_deferred) = try_request_scoped(
        TryRequestArgs {
            config: params.config,
            registry: params.registry,
            request: params.request,
            passthrough: params.passthrough,
            effective_stream: params.effective_stream,
            tier: params.tier,
            tier_name: params.tier_name,
            local_estimate: params.local_estimate,
            stream_first_event_timeout: params.stream_first_event_timeout,
            stream_idle_timeout: params.stream_idle_timeout,
            attempt_timeout: params.attempt_timeout,
            ratelimit_tracker: params.state.ratelimit_tracker.clone(),
            circuit_attempt: params.circuit_attempt,
            thought_signatures: params.state.thought_signatures.clone(),
            admission_permit: params.admission_permit,
            debug_capture: params.state.debug_capture.clone(),
            render_refusal_as_anthropic_text: params.frontend
                == crate::frontend::FrontendType::ClaudeCode,
            workload: params.workload,
            quota_tracker: params.state.quota_tracker.clone(),
            attempt_index: params.attempt_index,
            is_hedge: params.is_hedge,
            active_requests: params.state.retry_budget.active_requests(),
            is_strict: params.is_strict,
            compaction: params.compaction,
        },
        hook,
    )
    .await;
    SelectedAttempt {
        result,
        tier: params.tier.to_string(),
        tier_name: params.tier_name.to_string(),
        forced_non_streaming: params.forced_non_streaming,
        timer,
        hedge_launched: false,
        stream_deferred,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_stream_completion_hook(
    state: &AppState,
    config: &Config,
    route: &str,
    tier_name: &str,
    sticky_key: Option<&str>,
    frontend: crate::frontend::FrontendType,
) -> crate::sse::StreamCompletionHook {
    crate::sse::StreamCompletionHook::new(crate::sse::StreamCompletionInit {
        ewma_tracker: state.ewma_tracker.clone(),
        sticky_sessions: state.sticky_sessions.clone(),
        sticky_key: sticky_key.map(str::to_string),
        sticky_provider: config.resolve_provider(route).map(|p| p.name.clone()),
        route: route.to_string(),
        tier_name: tier_name.to_string(),
        started_at: std::time::Instant::now(),
        max_duration_secs: state.boot_infra.api_timeout_ms as f64 / 1000.0,
        frontend,
        circuit_attempt: None,
    })
}

pub(super) async fn try_request_scoped(
    args: TryRequestArgs<'_>,
    completion_hook: Option<crate::sse::StreamCompletionHook>,
) -> (Result<Response, TryRequestError>, bool) {
    let Some(hook) = completion_hook else {
        return (try_request(args).await, false);
    };
    let slot = Arc::new(parking_lot::Mutex::new(Some(hook)));
    let result = crate::sse::scope_stream_completion(slot.clone(), try_request(args)).await;
    let stream_deferred = result.is_ok() && slot.lock().is_none();
    (result, stream_deferred)
}

pub(super) async fn try_request(args: TryRequestArgs<'_>) -> Result<Response, TryRequestError> {
    let TryRequestArgs {
        config,
        registry,
        request,
        passthrough,
        effective_stream,
        tier,
        tier_name,
        local_estimate,
        stream_first_event_timeout,
        stream_idle_timeout,
        attempt_timeout,
        ratelimit_tracker,
        circuit_attempt,
        thought_signatures,
        admission_permit,
        debug_capture,
        render_refusal_as_anthropic_text,
        workload,
        quota_tracker,
        attempt_index,
        is_hedge,
        active_requests,
        is_strict,
        compaction,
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

    let mut encoded = super::encoders::encode_for_provider(
        provider,
        request,
        passthrough,
        tier,
        model_name.as_ref(),
        effective_stream,
        &chain,
        &thought_signatures,
    )
    .await?;

    super::reasoning::modulate_attempt_request(
        config,
        provider,
        tier,
        request,
        passthrough,
        &mut encoded.body,
        workload,
        &quota_tracker,
        attempt_index,
        is_hedge,
        active_requests,
        is_strict,
        compaction,
    );

    let protocol_args = TryRequestProtocolArgs {
        encoded,
        model_name: model_name.as_ref(),
        tier_name,
        ratelimit_key: tier,
        local_estimate,
        stream_first_event_timeout,
        stream_idle_timeout,
        attempt_timeout,
        ratelimit_tracker,
        circuit_attempt,
        thought_signatures,
        admission_permit,
        chain,
        debug_capture,
        render_refusal_as_anthropic_text,
    };

    match provider.protocol {
        ProviderProtocol::Openai | ProviderProtocol::Responses => {
            try_request_via_openai_protocol(config, provider, protocol_args).await
        }
        ProviderProtocol::Anthropic => {
            try_request_via_anthropic_protocol(config, provider, protocol_args).await
        }
    }
}

pub(super) struct TryRequestProtocolArgs<'a> {
    pub(super) encoded: super::encoders::EncodedUpstreamRequest,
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
    /// Remaining per-request deadline, applied as a per-request reqwest
    /// timeout. None when no deadline is set.
    pub(super) attempt_timeout: Option<Duration>,
    pub(super) ratelimit_tracker: Arc<RateLimitTracker>,
    pub(super) circuit_attempt: CircuitAttempt,
    pub(super) thought_signatures: Arc<super::ThoughtSignatureCache>,
    pub(super) admission_permit: crate::admission::AdmissionPermit,
    pub(super) chain: TransformerChain,
    pub(super) debug_capture: Option<Arc<DebugCapture>>,
    pub(super) render_refusal_as_anthropic_text: bool,
}

pub(crate) const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";

mod provider_overrides;
pub(super) use provider_overrides::{apply_provider_request_overrides, is_gemini_openai_endpoint};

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

fn embedded_or_stream_failure_kind(err: &TryRequestError) -> Option<CircuitFailureKind> {
    match err {
        TryRequestError::RateLimited(_) | TryRequestError::PluginRejected(_) => None,
        TryRequestError::Rejected(401 | 402 | 404 | 408, _) => {
            Some(CircuitFailureKind::EndpointAuthOrMissing)
        }
        TryRequestError::Rejected(_, _) => Some(CircuitFailureKind::ClientRejected),
        TryRequestError::Other(e) => {
            let msg = e.to_string();
            if is_context_window_rejection(&msg) || msg.contains("(code invalid_request_error)") {
                Some(CircuitFailureKind::ClientRejected)
            } else if msg.contains("timeout") {
                Some(CircuitFailureKind::Timeout)
            } else {
                Some(CircuitFailureKind::ConnectionOrTransport)
            }
        }
    }
}

pub(super) async fn try_request_via_openai_protocol(
    config: &Config,
    provider: &crate::config::Provider,
    args: TryRequestProtocolArgs<'_>,
) -> Result<Response, TryRequestError> {
    let TryRequestProtocolArgs {
        encoded,
        model_name,
        tier_name,
        ratelimit_key,
        local_estimate,
        stream_first_event_timeout,
        stream_idle_timeout,
        attempt_timeout,
        ratelimit_tracker,
        circuit_attempt,
        thought_signatures,
        admission_permit,
        chain,
        debug_capture,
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
    let super::encoders::EncodedUpstreamRequest {
        body: request_value,
        stream: stream_flag,
        preserve_responses_response,
    } = encoded;
    trace!(tier = tier_name, model = model_name, url = %url, "dispatching OpenAI/Responses upstream request");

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

    let mut request_builder = config
        .http_client()
        .post(&url)
        .headers(headers)
        .json(&request_value);
    if let Some(attempt_timeout) = attempt_timeout {
        request_builder = request_builder.timeout(attempt_timeout);
    }
    let resp = request_builder.send().await;

    // Handle connection errors with capture
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            circuit_attempt.record_reqwest_error(&e);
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
                circuit_attempt.record_http_status(status, false);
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
        circuit_attempt.record_http_status(status, is_context_window_rejection(&body));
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

        // Peek until semantic commit or embedded error in 200 stream.
        let byte_stream = match peek_until_semantic_commit(
            resp,
            provider.protocol,
            tier_name,
            ratelimit_key,
            &ratelimit_tracker,
            stream_first_event_timeout,
        )
        .await
        {
            Ok(stream) => stream,
            Err(error) => {
                if let Some(kind) = embedded_or_stream_failure_kind(&error) {
                    circuit_attempt.record_failure(kind);
                }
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

        let byte_stream = if provider_overrides::is_gemini_openai_endpoint(provider) {
            super::thought_signatures::tap_gemini_sse_stream(byte_stream, thought_signatures)
        } else {
            byte_stream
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
            circuit_attempt: Some(circuit_attempt),
        };
        let mut response = stream_response_translated(
            byte_stream,
            config.sse_buffer_size(),
            Some(ctx),
            model_name,
            chain,
        )
        .await;
        insert_ccr_tier_header(&mut response, tier_name);
        Ok(response)
    } else {
        // Extract rate limit headers for non-streaming.
        let rate_limit_info = extract_rate_limit_headers(&resp);

        // For non-streaming, translate the full response.
        let resp_status = resp.status().as_u16();
        let captured_headers = debug_capture
            .as_ref()
            .filter(|capture| capture.headers_enabled())
            .map(|_| sanitized_capture_headers(resp.headers()));
        let raw_body = resp.bytes().await.map_err(|e| {
            circuit_attempt.record_reqwest_error(&e);
            TryRequestError::Other(e.into())
        })?;
        let body = normalize_openai_response_body(raw_body.clone());

        // Check for embedded error in 200 body BEFORE recording success,
        // otherwise a failed request corrupts tier rate-limit state.
        if !preserve_responses_response {
            if let Err(error) = check_body_for_embedded_error_with_tracker(
                &body,
                tier_name,
                Some((ratelimit_key, &ratelimit_tracker)),
            ) {
                if let Some(kind) = embedded_or_stream_failure_kind(&error) {
                    circuit_attempt.record_failure(kind);
                }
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
                circuit_attempt.record_failure(CircuitFailureKind::ConnectionOrTransport);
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
        circuit_attempt.record_success();

        // Try to parse as OpenAI response and translate.
        if let Ok(openai_resp) = serde_json::from_slice::<OpenAIResponse>(&body) {
            if provider_overrides::is_gemini_openai_endpoint(provider) {
                thought_signatures.record_from_openai_response(&openai_resp);
            }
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
        encoded,
        model_name,
        tier_name,
        ratelimit_key,
        local_estimate,
        stream_first_event_timeout,
        stream_idle_timeout,
        attempt_timeout,
        ratelimit_tracker,
        circuit_attempt,
        thought_signatures: _,
        admission_permit,
        chain,
        debug_capture,
        render_refusal_as_anthropic_text: _,
    } = args;

    // Snapshot the route's 429 generation before dispatch so a later success
    // cannot clear a backoff recorded by an overlapping request's 429.
    let ratelimit_generation = ratelimit_tracker.generation(ratelimit_key);

    let url = provider_anthropic_messages_url(provider);
    let headers = build_anthropic_headers(provider)?;
    let super::encoders::EncodedUpstreamRequest {
        body: request_value,
        stream: stream_flag,
        preserve_responses_response: _,
    } = encoded;

    trace!(tier = tier_name, model = model_name, url = %url, "dispatching Anthropic-compatible upstream request");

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

    let mut request_builder = config
        .http_client()
        .post(&url)
        .headers(headers)
        .json(&request_value);
    if let Some(attempt_timeout) = attempt_timeout {
        request_builder = request_builder.timeout(attempt_timeout);
    }
    let resp = request_builder.send().await;

    // Handle connection errors with capture
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            circuit_attempt.record_reqwest_error(&e);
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
                circuit_attempt.record_http_status(status, false);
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
        circuit_attempt.record_http_status(status, is_context_window_rejection(&body));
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

    if stream_flag {
        // Use streaming token tracking for Anthropic protocol
        let rate_limit_info = extract_rate_limit_headers(&resp);
        let resp_status = resp.status().as_u16();
        let captured_headers = debug_capture
            .as_ref()
            .filter(|capture| capture.headers_enabled())
            .map(|_| sanitized_capture_headers(resp.headers()));

        // Peek until semantic commit or embedded error in 200 stream.
        let byte_stream = match peek_until_semantic_commit(
            resp,
            provider.protocol,
            tier_name,
            ratelimit_key,
            &ratelimit_tracker,
            stream_first_event_timeout,
        )
        .await
        {
            Ok(stream) => stream,
            Err(error) => {
                if let Some(kind) = embedded_or_stream_failure_kind(&error) {
                    circuit_attempt.record_failure(kind);
                }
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
            circuit_attempt: Some(circuit_attempt),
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
        let body = resp.bytes().await.map_err(|e| {
            circuit_attempt.record_reqwest_error(&e);
            TryRequestError::Other(e.into())
        })?;

        // Check for embedded error before recording success.
        if let Err(error) = check_body_for_embedded_error_with_tracker(
            &body,
            tier_name,
            Some((ratelimit_key, &ratelimit_tracker)),
        ) {
            if let Some(kind) = embedded_or_stream_failure_kind(&error) {
                circuit_attempt.record_failure(kind);
            }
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
        circuit_attempt.record_success();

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
#[path = "dispatch/tests.rs"]
mod canonicalization_tests;

#[cfg(test)]
#[path = "dispatch/unit_tests.rs"]
mod tests;
