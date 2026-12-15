// SPDX-License-Identifier: AGPL-3.0-or-later
//! Terminal response synthesis for exhausted cascades and response-header
//! correlation helpers.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};

/// One route observed rate-limited by this request, with the configured
/// display name used by `x-ccr-tier` and the route's own retry hint.
pub(crate) type RateLimitedRoute = (String, String, Option<std::time::Duration>);

/// One route deferred by the AIMD admission limiter: the full route plus the
/// configured display name.
pub(crate) type DeferredRoute = (String, String);

/// The per-route breakdown attached to a terminal failure response.
///
/// Every entry uses the same field names so a client can parse the array
/// without branching on the reason: `route` is always the full
/// `provider,model` route and `tier_name` is always the configured display
/// name used by the `x-ccr-tier` header.
pub(crate) fn exhaustion_details(
    rate_limited_tiers: &[RateLimitedRoute],
    deferred_tiers: &[DeferredRoute],
) -> Vec<serde_json::Value> {
    let mut details: Vec<_> = rate_limited_tiers
        .iter()
        .map(|(route, tier_name, retry_after)| {
            serde_json::json!({
                "route": route,
                "tier_name": tier_name,
                "reason": "rate_limited",
                "retry_after_ms": retry_after.map(|duration| duration.as_millis() as u64),
            })
        })
        .collect();
    details.extend(deferred_tiers.iter().map(|(route, tier_name)| {
        serde_json::json!({
            "route": route,
            "tier_name": tier_name,
            "reason": "admission_deferred",
        })
    }));
    details
}

/// Terminal response for a `on_error: "fail"` transformer rejection.
///
/// The payload is refused as a whole: no retry, no cascade to a tier whose
/// chain may omit the plugin, and no untransformed passthrough.
pub(crate) fn plugin_rejected_response(
    error: anyhow::Error,
    served_route: Option<&str>,
) -> Response {
    let plugin = error
        .downcast_ref::<crate::transformer::PluginStageError>()
        .map(|failure| failure.plugin.as_str());
    // The client response names the plugin but never includes the plugin's
    // stderr, which can carry the rejected payload or a secret from the
    // plugin's environment. The server log keeps the full detail.
    let message = match plugin {
        Some(plugin) => format!("request rejected by fail-mode plugin '{plugin}'"),
        None => "request rejected by a fail-mode transformer".to_string(),
    };
    let error_resp = serde_json::json!({
        "error": {
            "type": "api_error",
            "message": message,
            "code": "transform_rejected"
        }
    });
    let mut response = (StatusCode::INTERNAL_SERVER_ERROR, Json(error_resp)).into_response();
    // The rejection happened on one specific tier; naming it lets a client
    // see which backend was reached before the request was refused.
    if let Some(route) = served_route {
        response = attach_ccr_served_route(route, response);
    }
    response
}

pub(crate) fn attach_ccr_request_id(request_id: &str, mut response: Response) -> Response {
    if let Ok(value) = request_id.parse::<axum::http::HeaderValue>() {
        response.headers_mut().insert("x-ccr-request-id", value);
    }
    response
}

pub(crate) fn attach_ccr_served_route(route: &str, mut response: Response) -> Response {
    if let Ok(value) = route.parse::<axum::http::HeaderValue>() {
        response.headers_mut().insert("x-ccr-served-route", value);
    }
    response
}

pub(crate) fn rate_limit_exhausted_response(
    retry_after: Option<std::time::Duration>,
    rate_limited_tiers: &[RateLimitedRoute],
    strict_model: bool,
    deferred_tiers: &[DeferredRoute],
    served_route: Option<&str>,
) -> Response {
    let details = exhaustion_details(rate_limited_tiers, deferred_tiers);
    let error_resp = serde_json::json!({
        "error": {
            "type": "rate_limit_error",
            "message": "All candidate backend tiers are currently rate limited",
            "code": "rate_limited",
            "details": details
        }
    });

    let mut response = (StatusCode::TOO_MANY_REQUESTS, Json(error_resp)).into_response();
    if let Some(retry_after) = retry_after {
        if let Ok(value) = retry_after.as_secs().to_string().parse() {
            response.headers_mut().insert("retry-after", value);
        }
    }
    // `x-ccr-tier` carries the same configured display name dispatch uses, so
    // a provider with a custom `tier_name` keeps its established value. The
    // dedicated provenance header below carries the unambiguous full route.
    let last_tier_name = rate_limited_tiers
        .last()
        .map(|(_, tier_name, _)| tier_name.as_str())
        .or_else(|| {
            deferred_tiers
                .last()
                .map(|(_, tier_name)| tier_name.as_str())
        });
    if let Some(tier_name) = last_tier_name {
        if let Ok(value) = tier_name.parse() {
            response.headers_mut().insert("x-ccr-tier", value);
        }
    }
    // Provenance headers separate the two unavailable reasons, because the
    // established `x-ccr-rate-limited-tiers` name promises only true 429
    // routes. `x-ccr-exhausted-tiers` carries the union for clients that
    // just need to know which candidates were unavailable.
    let rate_limited = rate_limited_tiers
        .iter()
        .map(|(route, _, _)| route.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let deferred = deferred_tiers
        .iter()
        .map(|(route, _)| route.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let exhausted = rate_limited_tiers
        .iter()
        .map(|(route, _, _)| route.as_str())
        .chain(deferred_tiers.iter().map(|(route, _)| route.as_str()))
        .collect::<Vec<_>>()
        .join(",");
    for (name, value) in [
        ("x-ccr-rate-limited-tiers", rate_limited),
        ("x-ccr-deferred-tiers", deferred),
        ("x-ccr-exhausted-tiers", exhausted),
    ] {
        if let Ok(value) = value.parse::<axum::http::HeaderValue>() {
            response.headers_mut().insert(name, value);
        }
    }
    if let Some(route) = served_route {
        response = attach_ccr_served_route(route, response);
    }
    if strict_model {
        super::strict_model::mark_response(&mut response);
    }
    response
}

/// Terminal response for a cascade that failed for reasons other than a
/// rate limit (5xx, timeouts, deterministic rejections).
///
/// Server errors take precedence over rate limits for the status code, but
/// the rate-limit breakdown is not discarded: the same `details` array the
/// 429 carries is attached here so a mixed failure stays explainable.
pub(crate) fn service_unavailable_response(
    message: String,
    code: &str,
    rate_limited_tiers: &[RateLimitedRoute],
    deferred_tiers: &[DeferredRoute],
    served_route: Option<&str>,
    strict_model: bool,
) -> Response {
    let details = exhaustion_details(rate_limited_tiers, deferred_tiers);
    let mut error = serde_json::json!({
        "type": "server_error",
        "message": message,
        "code": code,
    });
    if !details.is_empty() {
        error["details"] = serde_json::Value::Array(details);
    }
    let error_resp = serde_json::json!({ "error": error });
    let mut response = (StatusCode::SERVICE_UNAVAILABLE, Json(error_resp)).into_response();
    if let Some(route) = served_route {
        response = attach_ccr_served_route(route, response);
    }
    if strict_model {
        super::strict_model::mark_response(&mut response);
    }
    response
}
