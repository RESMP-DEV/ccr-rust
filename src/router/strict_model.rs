// SPDX-License-Identifier: AGPL-3.0-or-later

//! Strict exact-model routing.
//!
//! A strict request names one `provider,model` route and must be served by
//! that route or fail. This module owns the opt-in parsing, route resolution,
//! and fail-closed validation; `handle_messages` only has to collapse its
//! candidate list when `ResolvedModel::strict` is present.

use axum::{
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};

use crate::config::Config;

/// Request header that opts one call into exact-model routing. Unknown
/// headers never reach the provider, so this stays router-local.
pub(super) const STRICT_MODEL_HEADER: &str = "x-ccr-strict-model";

/// Model-string form of the same opt-in for clients that cannot set custom
/// headers. The prefix is stripped before aliases and routing are resolved.
const STRICT_MODEL_PREFIX: &str = "strict:";

/// One exclusive route chosen for a strict request.
#[derive(Clone)]
pub(super) struct StrictRoute {
    pub route: String,
    pub tier_name: String,
}

/// The request model after `strict:` stripping and alias resolution, plus the
/// exclusive route when the request opted into strict routing.
pub(super) struct ResolvedModel {
    pub client_model: String,
    pub requested_model: String,
    pub strict: Option<StrictRoute>,
}

/// A strict request that cannot be honoured. Kept small so `resolve` can
/// return it by value; the caller turns it into the HTTP response.
pub(super) struct StrictModelError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl StrictModelError {
    fn new(status: StatusCode, code: &'static str, message: String) -> Self {
        Self {
            status,
            code,
            message,
        }
    }

    pub(super) fn into_response(self) -> Response {
        let mut response = (
            self.status,
            Json(serde_json::json!({
                "error": {
                    "type": "invalid_request_error",
                    "message": self.message,
                    "code": self.code
                }
            })),
        )
            .into_response();
        mark_response(&mut response);
        response
    }
}

pub(super) fn header_requested(headers: &HeaderMap) -> bool {
    headers
        .get(STRICT_MODEL_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

pub(super) fn mark_response(response: &mut Response) {
    response.headers_mut().insert(
        STRICT_MODEL_HEADER,
        axum::http::HeaderValue::from_static("true"),
    );
}

/// Resolve the client model and any strict opt-in.
///
/// `Ok(ResolvedModel { strict: None, .. })` keeps normal routing. `Err` is a
/// ready-to-return fail-closed response for a request that demanded strict
/// routing but did not name a usable route.
pub(super) fn resolve(
    config: &Config,
    headers: &HeaderMap,
    client_model: &str,
) -> Result<ResolvedModel, StrictModelError> {
    let (strict_model_syntax, client_model) = match client_model.strip_prefix(STRICT_MODEL_PREFIX) {
        Some(stripped) => (true, stripped.to_string()),
        None => (false, client_model.to_string()),
    };

    let requested_model = if client_model.contains(',') {
        client_model.clone()
    } else {
        config
            .router()
            .model_aliases
            .get(client_model.as_str())
            .map(|target| target.route().to_string())
            .unwrap_or_else(|| client_model.clone())
    };

    // strictDirect is a floor for explicit routes, not a change to unpinned
    // traffic: a request that never names a route keeps the normal chain.
    // Header and prefix opt-ins always demand an explicit route.
    let strict = strict_model_syntax
        || header_requested(headers)
        || (config.router().strict_direct && requested_model.contains(','));
    if !strict {
        return Ok(ResolvedModel {
            client_model,
            requested_model,
            strict: None,
        });
    }

    if config.router().ignore_direct && requested_model.contains(',') {
        return Err(StrictModelError::new(
            StatusCode::BAD_REQUEST,
            "strict_model_direct_routing_disabled",
            format!(
                "Router.ignoreDirect is enabled, so strict model routing cannot honor {requested_model}"
            ),
        ));
    }
    if !requested_model.contains(',') {
        return Err(StrictModelError::new(
            StatusCode::BAD_REQUEST,
            "strict_model_requires_route",
            format!(
                "Strict model routing requires an explicit provider,model route or a modelAliases entry; got '{client_model}'"
            ),
        ));
    }
    if config.resolve_provider(&requested_model).is_none() {
        return Err(StrictModelError::new(
            StatusCode::BAD_REQUEST,
            "strict_model_provider_not_found",
            format!(
                "Strict model routing requires a configured provider; '{requested_model}' does not name one"
            ),
        ));
    }
    if requested_model
        .split_once(',')
        .is_some_and(|(_, model)| model.is_empty())
    {
        return Err(StrictModelError::new(
            StatusCode::BAD_REQUEST,
            "strict_model_requires_model",
            format!("Strict model routing requires a nonempty model in '{requested_model}'"),
        ));
    }

    let tier_name = config.backend_abbreviation_with_config(&requested_model);
    Ok(ResolvedModel {
        client_model,
        requested_model: requested_model.clone(),
        strict: Some(StrictRoute {
            route: requested_model,
            tier_name,
        }),
    })
}
