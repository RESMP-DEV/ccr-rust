// SPDX-License-Identifier: AGPL-3.0-or-later
mod types;
pub use types::*;

mod reasoning_controls;
mod translate_request;
mod usage_metrics;

mod translate_response;

mod dispatch;
use dispatch::*;
pub(crate) use dispatch::{
    build_anthropic_headers, build_openai_headers, canonical_model_name, provider_endpoint_url,
};
mod encoders;
mod precommit;
mod reasoning;

mod streaming;
pub use streaming::{
    stream_anthropic_response_with_tracking, stream_response_translated, BoxByteStream,
};

mod strict_model;
mod terminal;
use terminal::{
    attach_ccr_request_id, attach_ccr_served_route, plugin_rejected_response,
    rate_limit_exhausted_response, service_unavailable_response, DeferredRoute, RateLimitedRoute,
};
mod web_search;
use web_search::apply_web_search_route;

mod cache_economics;
mod compaction;
mod dynamic_order;
pub mod routing_telemetry;
mod selection;
pub mod thought_signatures;

mod openai_compat;
pub use openai_compat::handle_chat_completions;

pub use crate::client_auth::require_client_auth;

mod responses_api;
pub use responses_api::handle_responses;

mod responses_protocol;

/// Content-free liveness by default; opt in to routing details for doctor.
pub async fn health(
    State(state): State<AppState>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if query.contains_key("details") {
        let policy = state.policy.load();
        let router = policy.config.router();
        Json(serde_json::json!({
            "status": "ok",
            "tiers": policy.config.backend_tiers(),
            "default": router.default,
            "build_sha": option_env!("BUILD_SHA").unwrap_or("unknown"),
            "config_schema_version": crate::config::CONFIG_SCHEMA_VERSION,
            "policy_sha256": router.policy_sha256,
        }))
        .into_response()
    } else {
        "ok".into_response()
    }
}

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use std::collections::{BTreeSet, HashSet};
#[cfg(feature = "gp")]
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tracing::{error, info, warn};

use crate::config::{ModelAliasTarget, RuntimePolicy};
use crate::frontend::{detect_frontend, FrontendType};
use crate::metrics::record_deterministic_rejection;
use crate::metrics::{
    record_anthropic_request_tools, record_anthropic_response_tools_from_response, record_failure,
    record_hedge_launched, record_hedge_win, record_hold_wait, record_primary_hedge_win,
    record_request_duration_with_frontend, record_request_with_frontend, record_retry_sweep,
    sync_ewma_gauge,
};

#[allow(clippy::too_many_arguments)]
async fn execute_attempt<'a>(
    state: &'a AppState,
    policy: &'a crate::config::RuntimePolicy,
    request: &AnthropicRequest,
    passthrough: &InboundPassthrough,
    tier: &str,
    tier_name: &str,
    hedge_tier: Option<(&str, &str)>,
    retry_permit: Option<crate::retry_budget::RetryPermit>,
    circuit_attempt: crate::circuit_breaker::CircuitAttempt,
    attempt: usize,
    frontend: FrontendType,
    telemetry_frontend: FrontendType,
    sticky_key: Option<&str>,
    local_estimate: u64,
    client_wants_stream: bool,
    request_deadline: Option<tokio::time::Instant>,
    workload: selection::RequestWorkload,
    is_strict: bool,
    compaction: compaction::CompactionKind,
) -> Option<SelectedAttempt<'a>> {
    let config = &policy.config;
    let primary_forced_non_streaming = forced_non_streaming(config, tier);
    let primary_effective_stream = client_wants_stream && !primary_forced_non_streaming;
    let retry_config = config.get_tier_retry(tier_name);
    // Clamp the attempt's first-event budget to the remaining per-request
    // deadline so a single tier cannot overshoot it; without a deadline the
    // tier's own budget is used unchanged.
    let first_event_budget = |full: std::time::Duration| -> std::time::Duration {
        match request_deadline {
            Some(deadline) => {
                full.min(deadline.saturating_duration_since(tokio::time::Instant::now()))
            }
            None => full,
        }
    };
    // The remaining deadline is also applied as a per-request reqwest
    // timeout, so a single non-streaming attempt (which has no first-event
    // budget) cannot outlive the cascade deadline either.
    let attempt_timeout = request_deadline
        .map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()));
    let provider = config.resolve_provider(tier);
    let provider_limit = provider.and_then(|p| p.max_inflight);
    let provider_token_limit = provider.and_then(|p| p.max_inflight_tokens);
    let admission_permit = state.admission_tracker.acquire(
        tier,
        provider_limit,
        local_estimate,
        provider_token_limit,
    )?;
    let primary_future = dispatch_attempt(AttemptDispatchParams {
        state,
        config,
        registry: &policy.transformer_registry,
        request,
        passthrough,
        tier,
        tier_name,
        effective_stream: primary_effective_stream,
        forced_non_streaming: primary_forced_non_streaming,
        local_estimate,
        stream_first_event_timeout: first_event_budget(retry_config.stream_first_event_timeout()),
        stream_idle_timeout: retry_config.stream_idle_timeout(),
        attempt_timeout,
        admission_permit,
        frontend,
        telemetry_frontend,
        sticky_key,
        circuit_attempt,
        workload,
        attempt_index: attempt,
        is_hedge: false,
        is_strict,
        compaction,
    });
    tokio::pin!(primary_future);
    let _primary_retry_permit = (retry_permit, attempt);

    let hedging = config.router().hedging;
    let Some((hedge_tier, hedge_tier_name)) = hedge_tier.filter(|_| hedging.enabled) else {
        return Some(primary_future.await);
    };

    let hedge_sleep =
        tokio::time::sleep(std::time::Duration::from_millis(hedging.ttft_threshold_ms));
    tokio::pin!(hedge_sleep);

    tokio::select! {
        // Preserve tier preference if both attempts become ready on the same
        // wakeup; the hedge must be earlier, not merely lucky scheduling.
        biased;
        selected = &mut primary_future => Some(selected),
        _ = &mut hedge_sleep => {
            let hedge_launch = state
                .retry_budget
                .acquire_retry(config.router().retry_budget_percent)
                .and_then(|retry_permit| {
                    let hedge_provider = config.resolve_provider(hedge_tier);
                    let admission_permit = state.admission_tracker.acquire(
                        hedge_tier,
                        hedge_provider.and_then(|p| p.max_inflight),
                        local_estimate,
                        hedge_provider.and_then(|p| p.max_inflight_tokens),
                    )?;
                    let circuit_attempt = state.circuit_breaker.acquire_attempt(hedge_tier).ok()?;
                    Some((retry_permit, admission_permit, circuit_attempt))
                });
            let Some((_hedge_retry_permit, hedge_admission_permit, hedge_circuit_attempt)) =
                hedge_launch
            else {
                return Some(primary_future.await);
            };
            let hedge_forced_non_streaming = forced_non_streaming(config, hedge_tier);
            let hedge_effective_stream = client_wants_stream && !hedge_forced_non_streaming;
            let hedge_retry_config = config.get_tier_retry(hedge_tier_name);
            let hedge_future = dispatch_attempt(AttemptDispatchParams {
                state,
                config,
                registry: &policy.transformer_registry,
                request,
                passthrough,
                tier: hedge_tier,
                tier_name: hedge_tier_name,
                effective_stream: hedge_effective_stream,
                forced_non_streaming: hedge_forced_non_streaming,
                local_estimate,
                stream_first_event_timeout: first_event_budget(
                    hedge_retry_config.stream_first_event_timeout(),
                ),
                stream_idle_timeout: hedge_retry_config.stream_idle_timeout(),
                attempt_timeout,
                admission_permit: hedge_admission_permit,
                frontend,
                telemetry_frontend,
                sticky_key,
                circuit_attempt: hedge_circuit_attempt,
                workload,
                attempt_index: attempt,
                is_hedge: true,
                is_strict,
                compaction,
            });
            tokio::pin!(hedge_future);
            record_hedge_launched();

            tokio::select! {
                biased;
                primary_sel = &mut primary_future => {
                    if primary_sel.result.is_ok() {
                        record_primary_hedge_win(tier);
                        Some(primary_sel.with_hedge())
                    } else {
                        // A failed primary is not a race win: await the in-flight hedge.
                        let hedge_sel = hedge_future.await;
                        if hedge_sel.result.is_ok() {
                            record_hedge_win(hedge_tier);
                            Some(hedge_sel.with_hedge())
                        } else {
                            Some(primary_sel.with_hedge())
                        }
                    }
                }
                hedge_sel = &mut hedge_future => {
                    if hedge_sel.result.is_ok() {
                        record_hedge_win(hedge_tier);
                        Some(hedge_sel.with_hedge())
                    } else {
                        // A hedge failure must not kill a still-running primary.
                        let primary_sel = primary_future.await;
                        if primary_sel.result.is_ok() {
                            record_primary_hedge_win(tier);
                            Some(primary_sel.with_hedge())
                        } else {
                            Some(hedge_sel.with_hedge())
                        }
                    }
                }
            }
        }
    }
}

// ============================================================================
// Request Handler
// ============================================================================

/// Record that one route was rate-limited, keeping the first observation of
/// each full `provider,model` route. The terminal 429 reports this list, so a
/// client-visible failure names every exhausted candidate without conflating
/// sibling models on one provider. The configured `tier_name` travels with the
/// route because that display name, not the provider prefix, is the documented
/// `x-ccr-tier` contract.
fn note_rate_limited_tier(
    tiers: &mut Vec<RateLimitedRoute>,
    route: &str,
    tier_name: &str,
    retry_after: Option<std::time::Duration>,
) {
    if tiers.iter().any(|(tier, _, _)| tier == route) {
        return;
    }
    tiers.push((route.to_string(), tier_name.to_string(), retry_after));
}

pub async fn handle_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<AnthropicRequest>,
) -> Response {
    let policy = state.policy_snapshot();
    handle_messages_with_policy_and_context(
        state,
        policy,
        headers,
        request,
        InboundPassthrough::default(),
        None,
    )
    .await
}

async fn handle_messages_with_context(
    state: AppState,
    headers: HeaderMap,
    request: AnthropicRequest,
    passthrough: InboundPassthrough,
    frontend: FrontendType,
) -> Response {
    let policy = state.policy_snapshot();
    handle_messages_with_policy_and_context(
        state,
        policy,
        headers,
        request,
        passthrough,
        Some(frontend),
    )
    .await
}

async fn handle_messages_with_policy_and_context(
    state: AppState,
    policy: Arc<RuntimePolicy>,
    headers: HeaderMap,
    request: AnthropicRequest,
    passthrough: InboundPassthrough,
    frontend_override: Option<FrontendType>,
) -> Response {
    let active_streams = state.active_streams.clone();
    crate::metrics::scope_active_stream_counter(
        active_streams,
        handle_messages_scoped(
            state,
            policy,
            headers,
            request,
            passthrough,
            frontend_override,
        ),
    )
    .await
}

async fn handle_messages_scoped(
    state: AppState,
    policy: Arc<RuntimePolicy>,
    headers: HeaderMap,
    request: AnthropicRequest,
    passthrough: InboundPassthrough,
    frontend_override: Option<FrontendType>,
) -> Response {
    let guard = ActiveRequestGuard::new(&state.retry_budget);
    let start = std::time::Instant::now();
    let config = &policy.config;
    let tiers = config.backend_tiers();
    let ccr_request_id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
    let worker_run_id: Option<String> = headers
        .get("x-ccr-worker-run-id")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim())
        .filter(|v| !v.is_empty() && v.len() <= 128 && v.chars().all(|c| c.is_ascii_graphic()))
        .map(|v| v.to_string());

    let mut request = request;

    let resolved_model = match strict_model::resolve(config, &headers, &request.model) {
        Ok(resolved) => resolved,
        Err(error) => {
            return attach_ccr_request_id(&ccr_request_id, error.into_response());
        }
    };
    if resolved_model.client_model != request.model {
        request.model = resolved_model.client_model.clone();
    }
    let strict_model = resolved_model.strict.is_some();
    let requested_model = resolved_model.requested_model.as_str();

    // Remember original stream flag; per-provider override is applied inside the tier loop
    let client_wants_stream = request.stream.unwrap_or(false);

    // Serialize messages to JSON values once for pre-request token audit and
    // context-gated candidate selection. The BPE estimation is CPU-bound, so
    // it runs off the async runtime thread in a blocking task with owned
    // copies of the request payload.
    let blocking_messages = request.messages.clone();
    let blocking_system = request.system.clone();
    let blocking_tools = request.tools.clone();
    let (_, _, token_components) = tokio::task::spawn_blocking(move || {
        let msg_values: Vec<serde_json::Value> = blocking_messages
            .iter()
            .filter_map(|m| serde_json::to_value(m).ok())
            .collect();
        let tool_values: Option<Vec<serde_json::Value>> = blocking_tools;
        let components = crate::metrics::estimate_request_token_components(
            &msg_values,
            blocking_system.as_ref(),
            tool_values.as_deref(),
        );
        (msg_values, tool_values, components)
    })
    .await
    .unwrap_or_else(|_| {
        let msg_values: Vec<serde_json::Value> = request
            .messages
            .iter()
            .filter_map(|m| serde_json::to_value(m).ok())
            .collect();
        let tool_values: Option<Vec<serde_json::Value>> = request.tools.clone();
        let components = crate::metrics::estimate_request_token_components(
            &msg_values,
            request.system.as_ref(),
            tool_values.as_deref(),
        );
        (msg_values, tool_values, components)
    });
    let admission_token_estimate = token_components.0 + token_components.1 + token_components.2;

    let workload = selection::RequestWorkload::from_request(&request, admission_token_estimate);
    let compaction = compaction::detect_compaction(&headers, &request, &passthrough);

    let (mut ordered, mut pinned_prefix_len) = selection::candidate_order_with_telemetry(
        config,
        &state.ewma_tracker,
        &state.quota_tracker,
        &tiers,
        &resolved_model,
        workload,
        Some(&state.routing_telemetry),
    );

    // Check for web search
    if apply_web_search_route(
        &config.router().web_search,
        strict_model,
        &mut request,
        &mut ordered,
        &mut pinned_prefix_len,
    ) {
        tracing::info!("Web search enabled, prepending {}", ordered[0].0);
    }

    #[cfg(feature = "gp")]
    let gp_plan = if strict_model {
        None
    } else {
        policy.gp_router.as_ref().map(|gp_router| {
            let active_streams = state.active_streams.load(Ordering::Relaxed);
            let features = selection::gp_request_features(&request);
            gp_router.plan_rerank_features(
                &ordered,
                &features,
                config,
                active_streams,
                state.max_streams,
                pinned_prefix_len,
            )
        })
    };
    #[cfg(feature = "gp")]
    if let Some(plan) = gp_plan.as_ref() {
        // strictTierOrder is a preference-chain contract: GP's latency/cost
        // ordering must not reorder it. The plan is still adopted for
        // record_attempt observations so fitted surrogates stay usable for
        // non-strict requests.
        if !config.router().strict_tier_order {
            ordered = plan.ordered.clone();
        }
    }

    let sticky_key = if strict_model || !config.router().sticky_sessions.enabled {
        None
    } else {
        selection::sticky_conversation_key(&request)
    };
    let dynamic_enabled = config
        .router()
        .dynamic_order
        .as_ref()
        .is_some_and(|order| order.enabled);
    let sticky_provider = sticky_key
        .as_deref()
        .and_then(|key| state.sticky_sessions.preferred_provider(key));
    if !dynamic_enabled {
        if let Some(key) = sticky_key.as_deref() {
            state
                .sticky_sessions
                .stable_partition(key, &mut ordered, pinned_prefix_len);
        }
    }
    let dynamic_pinned =
        selection::dynamic_pinned_prefix_len(config, &resolved_model, &ordered, pinned_prefix_len);
    let dynamic_order_outcome = dynamic_order::apply_dynamic_order(
        config,
        &state.quota_tracker,
        &ordered,
        dynamic_pinned,
        chrono::Utc::now(),
        workload.prompt_tokens,
        sticky_provider.as_deref(),
    );
    if let Some(outcome) = dynamic_order_outcome.as_ref() {
        ordered = outcome.ordered.clone();
        let sticky_tier = sticky_provider.as_deref().and_then(|provider| {
            ordered
                .iter()
                .find(|(tier, _)| tier.split(',').next() == Some(provider))
                .map(|(tier, _)| tier.clone())
        });
        state.routing_telemetry.record_decision(
            &ccr_request_id,
            requested_model,
            workload.prompt_tokens,
            sticky_tier.as_deref(),
            outcome.cache_bonus,
            outcome.scored.clone(),
            outcome.reordered,
            chrono::Utc::now(),
        );
    }

    // Detect frontend type from headers and request. OpenAI-compatible callers
    // pass the type detected from their original body so attribution does not
    // depend on the Anthropic intermediate representation.
    let body_json = serde_json::to_value(&request).unwrap_or_else(|error| {
        warn!(error = %error, "Failed to serialize request for tool telemetry");
        serde_json::Value::Object(serde_json::Map::new())
    });
    // Telemetry attribution uses the frontend detected from the caller's original
    // body; behavior flags below must use the frontend of the normalized request,
    // since normalization (e.g. a role-less message becoming role user) can change
    // the classification.
    let telemetry_frontend =
        frontend_override.unwrap_or_else(|| detect_frontend(&headers, &body_json));
    let frontend = detect_frontend(&headers, &body_json);
    record_anthropic_request_tools(&body_json, telemetry_frontend);
    info!(
        req_id = %ccr_request_id,
        worker_run_id = worker_run_id.as_deref(),
        "Incoming request for model: {} (frontend: {:?})",
        request.model, frontend
    );
    // Per-sweep cascade state; re-initialized at the top of each sweep loop
    // iteration and consumed by the terminal synthesis after it exits. The
    // four initialized bindings are read on the loop-top maxHoldMs break
    // path, which can exit before the first sweep's reset block runs;
    // `saw_retryable_failure` is only read past the reset, so it stays
    // deferred-initialized.
    let mut saw_rate_limit = false;
    let mut saw_non_rate_limit_failure = false;
    let mut saw_admission_deferral = false;
    let mut deferred_tiers: Vec<DeferredRoute> = Vec::new();
    // Transient failures (5xx, timeouts, connection errors) as opposed to
    // deterministic rejections; only these justify another retry sweep.
    let mut saw_retryable_failure;
    let mut retry_after_hint: Option<std::time::Duration> = None;
    // Every route this request saw rate-limited, with the reason it was
    // unavailable. The synthesized terminal 429 reports this list so a
    // client-visible failure explains which candidates were exhausted and
    // why, instead of a bare "all candidates rate limited".
    let mut rate_limited_tiers: Vec<RateLimitedRoute> = Vec::new();
    // The full route of the last tier this request actually reached. Error
    // responses name it in `x-ccr-served-route` so a client can tell which
    // backend was tried before the cascade failed. It is deliberately kept
    // across sweeps: the last route reached by the whole request is what a
    // client needs, not the last route of the final sweep.
    let mut last_attempted_route: Option<String> = None;

    // One sweep = one full pass over the ordered tier list. With retrySweeps
    // enabled, a sweep that exhausts without success sleeps for a cooldown
    // and re-cascades instead of synthesizing a terminal 429/503, keeping
    // the client's request in flight so harness-level retry limits (Claude
    // Code, Codex, ...) are never reached.
    let sweeps = config.router().retry_sweeps.clone();
    let hold_deadline = (sweeps.max_hold_ms > 0)
        .then(|| start + std::time::Duration::from_millis(sweeps.max_hold_ms));
    // A true per-request cascade deadline. Unlike maxHoldMs, this bounds the
    // first cascade too: it stops the cascade from starting new tiers and
    // clamps each attempt's first-event budget to the time remaining, so the
    // sum of per-tier first-event budgets can never exceed the deadline.
    let request_deadline = (config.router().request_deadline_ms > 0).then(|| {
        tokio::time::Instant::now()
            + std::time::Duration::from_millis(config.router().request_deadline_ms)
    });
    let mut deadline_exhausted = false;
    let mut sweep: usize = 0;
    let mut total_attempts: usize = 0;
    // Tiers that returned a deterministic 4xx rejection in an earlier sweep.
    // Retrying them cannot change the outcome, so later sweeps skip them
    // entirely instead of re-attempting once per sweep while sibling tiers
    // keep the request alive.
    let mut rejected_tiers: HashSet<String> = HashSet::new();

    loop {
        // Honor the wall-clock hold cap before spending another sweep, not
        // only after one: without this check a sweep started just before the
        // deadline would run its full attempt/backoff sequence past the cap.
        // The cooldown below is clamped to the remaining budget for the same
        // reason. Gated on sweep > 0 so the very first cascade always runs
        // (and so a sweeps-disabled config is unaffected).
        if sweep > 0 && hold_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            info!(
                held_ms = start.elapsed().as_millis() as u64,
                "retrySweeps maxHoldMs reached; surfacing failure"
            );
            break;
        }

        // Reset per-sweep cascade state so the terminal response reflects
        // the last sweep rather than a stale mix across sweeps.
        saw_rate_limit = false;
        saw_non_rate_limit_failure = false;
        saw_admission_deferral = false;
        saw_retryable_failure = false;
        retry_after_hint = None;
        rate_limited_tiers.clear();
        deferred_tiers.clear();
        let mut retry_budget_exhausted = false;

        // A tier at its AIMD limit is deferred to the end of this pass. This
        // is local to the pass: another tier may still admit immediately, and
        // the deferred tier is reconsidered on the next sweep.
        let mut admission_ready: Vec<&(String, String)> = Vec::new();
        let mut admission_deferred: Vec<&(String, String)> = Vec::new();
        for entry @ (tier, _) in &ordered {
            let provider = config.resolve_provider(tier);
            let provider_limit = provider.and_then(|p| p.max_inflight);
            let provider_token_limit = provider.and_then(|p| p.max_inflight_tokens);
            if state.admission_tracker.at_capacity(
                tier.as_str(),
                provider_limit,
                admission_token_estimate,
                provider_token_limit,
            ) {
                admission_deferred.push(entry);
            } else {
                admission_ready.push(entry);
            }
        }
        let all_admission_deferred =
            !ordered.is_empty() && admission_deferred.len() == ordered.len();
        let ready_len = admission_ready.len();
        let pass_order: Vec<&(String, String)> = admission_ready
            .into_iter()
            .chain(admission_deferred.iter().copied())
            .collect();
        let mut circuit_skipped: Vec<(bool, &(String, String))> = Vec::new();
        let mut pass_cursor = 0usize;
        let mut in_fail_open_fallback = false;

        // Try each tier with retries, then fail open over skipped cooling routes if needed.
        loop {
            let (pass_index, entry, mut initial_circuit) = if !in_fail_open_fallback {
                if pass_cursor < pass_order.len() {
                    let idx = pass_cursor;
                    pass_cursor += 1;
                    (idx, pass_order[idx], None)
                } else if !circuit_skipped.is_empty() && !deadline_exhausted {
                    in_fail_open_fallback = true;
                    continue;
                } else {
                    break;
                }
            } else {
                if request_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                    deadline_exhausted = true;
                    saw_retryable_failure = true;
                    break;
                }
                let Some((entry, attempt)) = state.circuit_breaker.acquire_fallback_attempt(
                    &mut circuit_skipped,
                    &rejected_tiers,
                    &state.ratelimit_tracker,
                    config,
                ) else {
                    break;
                };
                (pass_order.len(), entry, Some(attempt))
            };
            let (tier, tier_name) = entry;
            if rejected_tiers.contains(tier) {
                tracing::debug!(tier = %tier_name, "Skipping deterministically rejected tier");
                continue;
            }
            // Stop the cascade at the per-request deadline rather than letting
            // the next tier spend its own first-event budget past it. The
            // in-flight attempt that just returned already clamped its budget
            // to the remaining time, so this check is the between-tier guard.
            if request_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                info!(
                    held_ms = start.elapsed().as_millis() as u64,
                    "requestDeadlineMs reached; stopping the tier cascade"
                );
                deadline_exhausted = true;
                saw_retryable_failure = true;
                break;
            }
            let honor_remaining = config
                .resolve_provider(tier)
                .map(|p| p.honor_ratelimit_headers)
                .unwrap_or(true);
            if state
                .ratelimit_tracker
                // Keyed by the full `provider,model` route so backoff incurred by
                // one model never skips a sibling model on the same provider.
                .should_skip_tier(tier.as_str(), honor_remaining)
            {
                saw_rate_limit = true;
                note_rate_limited_tier(
                    &mut rate_limited_tiers,
                    tier,
                    tier_name,
                    state.ratelimit_tracker.backoff_remaining(tier.as_str()),
                );
                // Carry the tracker's live backoff window into this sweep's
                // Retry-After hint so an all-skipped sweep still cools down
                // for the actual recovery time (and the terminal 429 keeps
                // a meaningful retry-after header) instead of falling back
                // to the bare sweepCooldownMs floor.
                if let Some(remaining) = state.ratelimit_tracker.backoff_remaining(tier.as_str()) {
                    retry_after_hint = match retry_after_hint {
                        Some(current) => Some(current.max(remaining)),
                        None => Some(remaining),
                    };
                }
                tracing::debug!(tier = %tier_name, "Skipping rate-limited tier");
                continue;
            }
            if initial_circuit.is_none() {
                match state.circuit_breaker.acquire_attempt(tier.as_str()) {
                    Ok(attempt) => initial_circuit = Some(attempt),
                    Err(retry_after) => {
                        tracing::debug!(
                            tier = %tier_name,
                            retry_after_secs = retry_after.as_secs(),
                            "Skipping circuit-open tier"
                        );
                        if state
                            .circuit_breaker
                            .is_endpoint_auth_or_missing_open(tier.as_str())
                        {
                            continue;
                        }
                        saw_non_rate_limit_failure = true;
                        saw_retryable_failure = true;
                        circuit_skipped.push((pass_index < ready_len, entry));
                        continue;
                    }
                }
            }
            // Pre-request token audit: record the cached component estimate
            // per tier rather than re-running the BPE pass on every tier.
            let local_estimate = {
                let (input, system, tools) = token_components;
                crate::metrics::record_pre_request_tokens_from_components(
                    tier_name,
                    (input, system, tools),
                );
                token_components.0 + token_components.1 + token_components.2
            };

            let retry_config = config.get_tier_retry(tier_name);
            let max_retries = retry_config.max_retries;
            let hedge_tier = if !in_fail_open_fallback && config.router().hedging.enabled {
                pass_order
                    .get(pass_index + 1)
                    .map(|(next_tier, next_tier_name)| (next_tier.clone(), next_tier_name.clone()))
                    .filter(|(next_tier, _)| !rejected_tiers.contains(next_tier))
            } else {
                None
            };

            for attempt in 0..=max_retries {
                let attempt_circuit = match initial_circuit.take() {
                    Some(c) => c,
                    None => match state.circuit_breaker.acquire_attempt(tier.as_str()) {
                        Ok(c) => c,
                        Err(_) => break,
                    },
                };
                let is_probe = attempt_circuit.is_probe();
                let is_fail_open = attempt_circuit.is_fail_open();
                // The retry budget bounds retry amplification, which is the
                // repeated attempt on a tier that already failed. A cascade
                // to a different tier is not amplification: it is the
                // failover contract, and charging it here meant a saturated
                // budget abandoned the request before a healthy later tier
                // was ever tried, turning a recoverable 429 into a terminal
                // one. Only a retry of the same tier draws from the budget.
                let retry_permit = if attempt > 0 {
                    match state
                        .retry_budget
                        .acquire_retry(config.router().retry_budget_percent)
                    {
                        Some(permit) => Some(permit),
                        None => {
                            // Stop retrying this tier, continue through the
                            // remaining tiers' first attempts, and then stop
                            // additional sweeps. The budget limits retry
                            // amplification without hiding an eligible
                            // fallback in the current cascade.
                            retry_budget_exhausted = true;
                            break;
                        }
                    }
                } else {
                    None
                };
                info!(
                    sweep,
                    req_id = %ccr_request_id,
                    worker_run_id = worker_run_id.as_deref(),
                    "Trying {} ({}), attempt {}/{}",
                    tier,
                    tier_name,
                    attempt + 1,
                    max_retries + 1
                );

                let effective_timeout_secs = state.boot_infra.api_timeout_ms as f64 / 1000.0;
                let Some(SelectedAttempt {
                    result,
                    tier,
                    tier_name,
                    forced_non_streaming,
                    mut timer,
                    hedge_launched,
                    stream_deferred,
                }) = execute_attempt(
                    &state,
                    &policy,
                    &request,
                    &passthrough,
                    tier,
                    tier_name,
                    hedge_tier
                        .as_ref()
                        .map(|(tier, name)| (tier.as_str(), name.as_str())),
                    retry_permit,
                    attempt_circuit,
                    attempt,
                    frontend,
                    telemetry_frontend,
                    sticky_key.as_deref(),
                    local_estimate,
                    client_wants_stream,
                    request_deadline,
                    workload,
                    strict_model,
                    compaction,
                )
                .await
                else {
                    // Admission deferral launched no primary attempt, so it
                    // must not be reported as an upstream attempt. It is a
                    // rate-limit-shaped signal for terminal synthesis, not a
                    // deterministic non-rate-limit failure.
                    saw_admission_deferral = true;
                    state.routing_telemetry.record_admission_deferred(tier);
                    saw_retryable_failure = true;
                    if !deferred_tiers.iter().any(|(existing, _)| existing == tier) {
                        deferred_tiers.push((tier.to_string(), tier_name.to_string()));
                    }
                    if is_fail_open {
                        break;
                    }
                    continue;
                };
                total_attempts += 1;
                total_attempts += usize::from(hedge_launched);
                let tier = tier.as_str();
                let tier_name = tier_name.as_str();
                // The attempt reached the upstream transport, so this route is
                // the one a terminal error response must name.
                last_attempted_route = Some(tier.to_string());

                match result {
                    Ok(response) => {
                        if stream_deferred {
                            let (attempt_start, _) = timer.disarm();
                            #[cfg(feature = "gp")]
                            if let (Some(gp_router), Some(plan)) =
                                (policy.gp_router.as_ref(), gp_plan.as_ref())
                            {
                                gp_router.record_attempt(
                                    plan,
                                    tier,
                                    attempt,
                                    Some(attempt_start.elapsed().as_secs_f64()),
                                    config,
                                );
                            }
                            record_request_with_frontend(tier_name, telemetry_frontend);
                            info!(
                                req_id = %ccr_request_id,
                                worker_run_id = worker_run_id.as_deref(),
                                "Streaming started on {} after {:.2}s (pre-commit {:.3}s)",
                                tier_name,
                                start.elapsed().as_secs_f64(),
                                attempt_start.elapsed().as_secs_f64()
                            );
                        } else {
                            let attempt_duration =
                                timer.finish_success_with_limit(effective_timeout_secs);
                            #[cfg(feature = "gp")]
                            if let (Some(gp_router), Some(plan)) =
                                (policy.gp_router.as_ref(), gp_plan.as_ref())
                            {
                                gp_router.record_attempt(
                                    plan,
                                    tier,
                                    attempt,
                                    Some(attempt_duration),
                                    config,
                                );
                            }
                            let total_duration = start.elapsed().as_secs_f64();
                            if let Some(key) = sticky_key.as_deref() {
                                if let Some(provider) = config
                                    .resolve_provider(tier)
                                    .map(|provider| provider.name.clone())
                                {
                                    state.sticky_sessions.remember(key, &provider);
                                }
                            }
                            record_request_with_frontend(tier_name, telemetry_frontend);
                            record_request_duration_with_frontend(
                                tier_name,
                                total_duration,
                                telemetry_frontend,
                            );
                            sync_ewma_gauge(&state.ewma_tracker);
                            info!(
                                req_id = %ccr_request_id,
                                worker_run_id = worker_run_id.as_deref(),
                                "Success on {} after {:.2}s (attempt {:.3}s)",
                                tier_name, total_duration, attempt_duration
                            );
                        }

                        state
                            .routing_telemetry
                            .record_outcome(&ccr_request_id, tier, true);
                        let response = record_anthropic_response_tools_from_response(
                            response,
                            telemetry_frontend,
                        )
                        .await;

                        // If client wanted streaming but we forced non-streaming for this provider,
                        // wrap the JSON response as pseudo-SSE so Claude CLI can parse it.
                        if client_wants_stream && forced_non_streaming {
                            let mut response = streaming::wrap_json_response_as_sse(
                                response,
                                frontend == FrontendType::Codex,
                            )
                            .await;
                            if strict_model {
                                strict_model::mark_response(&mut response);
                            }
                            if response.status().is_success() {
                                cache_economics::attach_cache_economics_header(
                                    &mut response,
                                    config,
                                    &state.quota_tracker,
                                    tier,
                                );
                            }
                            let guard = guard.with_stream_guard_if_sse(&response);
                            let response = attach_ccr_served_route(
                                tier,
                                attach_ccr_request_id(&ccr_request_id, response),
                            );
                            return maybe_attach_request_guard(response, guard);
                        }

                        let mut response = response;
                        if strict_model {
                            strict_model::mark_response(&mut response);
                        }
                        if response.status().is_success() {
                            cache_economics::attach_cache_economics_header(
                                &mut response,
                                config,
                                &state.quota_tracker,
                                tier,
                            );
                        }
                        let response = attach_ccr_served_route(
                            tier,
                            attach_ccr_request_id(&ccr_request_id, response),
                        );
                        return maybe_attach_request_guard(response, guard);
                    }
                    Err(TryRequestError::RateLimited(retry_after)) => {
                        // Dispatch records the 429 (tracker, hit and backoff
                        // metrics) before returning this error; only the EWMA
                        // bookkeeping and tier transition happen here. The
                        // rejection is sub-second, so a full-timeout failure
                        // sample would poison the latency tracker.
                        let _ = timer.disarm();
                        state.admission_tracker.record_rejection(tier);
                        #[cfg(feature = "gp")]
                        if let (Some(gp_router), Some(plan)) =
                            (policy.gp_router.as_ref(), gp_plan.as_ref())
                        {
                            gp_router.record_attempt(plan, tier, attempt, None, config);
                        }
                        saw_rate_limit = true;
                        note_rate_limited_tier(
                            &mut rate_limited_tiers,
                            tier,
                            tier_name,
                            retry_after,
                        );
                        retry_after_hint = match (retry_after_hint, retry_after) {
                            (Some(current), Some(candidate)) => Some(current.max(candidate)),
                            (None, some) => some,
                            (some, None) => some,
                        };
                        sync_ewma_gauge(&state.ewma_tracker);
                        warn!(
                            req_id = %ccr_request_id,
                            worker_run_id = worker_run_id.as_deref(),
                            "Rate limited on {} attempt {} (retry-after: {:?})",
                            tier_name,
                            attempt + 1,
                            retry_after
                        );
                        record_failure(tier_name, "rate_limited");
                        // Skip remaining retries for this tier - move to next
                        break;
                    }
                    Err(TryRequestError::Rejected(code, e)) => {
                        if matches!(code, 401..=404) {
                            let _ = timer.disarm();
                        } else {
                            timer.finish_failure_with_limit(effective_timeout_secs);
                        }
                        #[cfg(feature = "gp")]
                        if let (Some(gp_router), Some(plan)) =
                            (policy.gp_router.as_ref(), gp_plan.as_ref())
                        {
                            gp_router.record_attempt(plan, tier, attempt, None, config);
                        }
                        if !matches!(code, 401..=404) {
                            saw_non_rate_limit_failure = true;
                        }
                        sync_ewma_gauge(&state.ewma_tracker);
                        warn!(
                            req_id = %ccr_request_id,
                            worker_run_id = worker_run_id.as_deref(),
                            "Failed {} attempt {}: {}", tier_name, attempt + 1, e
                        );
                        record_failure(tier_name, "provider_rejected");
                        record_deterministic_rejection(tier_name);
                        info!(
                            req_id = %ccr_request_id,
                            worker_run_id = worker_run_id.as_deref(),
                            tier = tier_name,
                            code, "deterministic upstream rejection; not retrying this tier"
                        );
                        // Retrying cannot change a 401/402/403/404 outcome, and
                        // the retry load can trip provider-wide rate limits that
                        // block sibling models. Fail this tier immediately, and
                        // remember the rejection so later sweeps skip the tier
                        // instead of re-attempting it once per sweep.
                        rejected_tiers.insert(tier.to_string());
                        break;
                    }
                    Err(TryRequestError::PluginRejected(e)) => {
                        timer.finish_failure_with_limit(effective_timeout_secs);
                        #[cfg(feature = "gp")]
                        if let (Some(gp_router), Some(plan)) =
                            (policy.gp_router.as_ref(), gp_plan.as_ref())
                        {
                            gp_router.record_attempt(plan, tier, attempt, None, config);
                        }
                        sync_ewma_gauge(&state.ewma_tracker);
                        error!(
                            tier = tier_name,
                            "fail-mode transformer rejected the request; not retrying or cascading: {e}"
                        );
                        record_failure(tier_name, "transform_rejected");
                        state
                            .routing_telemetry
                            .record_outcome(&ccr_request_id, tier, false);
                        // `on_error: "fail"` exists so a correctness-critical
                        // transform (PII redaction) is never bypassed. Retrying
                        // the same tier re-runs a deterministic failure, and
                        // cascading would reach a tier whose chain may not
                        // include the plugin at all, forwarding the untransformed
                        // payload. Reject the whole request here instead.
                        return attach_ccr_request_id(
                            &ccr_request_id,
                            plugin_rejected_response(e, Some(tier)),
                        );
                    }
                    Err(TryRequestError::Other(e)) => {
                        timer.finish_failure_with_limit(effective_timeout_secs);
                        #[cfg(feature = "gp")]
                        if let (Some(gp_router), Some(plan)) =
                            (policy.gp_router.as_ref(), gp_plan.as_ref())
                        {
                            gp_router.record_attempt(plan, tier, attempt, None, config);
                        }
                        saw_non_rate_limit_failure = true;
                        saw_retryable_failure = true;
                        sync_ewma_gauge(&state.ewma_tracker);
                        warn!(
                            req_id = %ccr_request_id,
                            worker_run_id = worker_run_id.as_deref(),
                            "Failed {} attempt {}: {}", tier_name, attempt + 1, e
                        );
                        record_failure(tier_name, "request_failed");
                        if is_probe || is_fail_open || state.circuit_breaker.is_open(tier) {
                            break;
                        }

                        if attempt < max_retries {
                            // Get current EWMA for this tier for dynamic backoff scaling
                            let ewma = state.ewma_tracker.get_latency(tier_name).map(|(e, _)| e);
                            let backoff = retry_config.backoff_duration_with_ewma(attempt, ewma);
                            info!(
                                tier = tier_name,
                                attempt = attempt + 1,
                                backoff_ms = backoff.as_millis(),
                                ewma = ewma
                                    .map(|e| format!("{:.3}s", e))
                                    .unwrap_or_else(|| "N/A".to_string()),
                                "sleeping before retry"
                            );
                            tokio::time::sleep(backoff).await;
                        }
                    }
                }
            }
        } // end of per-sweep tier loop

        // The per-request deadline fired mid-cascade: surface the terminal
        // failure now instead of holding the request open for another sweep.
        if deadline_exhausted {
            break;
        }

        // The sweep exhausted without a success return. Decide whether to
        // hold the request open and cascade again (retrySweeps) or fall
        // through to the synthesized terminal response below.
        if !sweeps.enabled || retry_budget_exhausted || !(saw_rate_limit || saw_retryable_failure) {
            // Sweeps disabled, the retry budget is spent after completing
            // this cascade, or every tier failed deterministically
            // (401/402/403/404): another sweep cannot change that outcome.
            // The terminal response still reflects this sweep's own failure
            // mix (429 vs 503).
            break;
        }
        if sweeps.max_sweeps > 0 && sweep >= sweeps.max_sweeps {
            info!(sweep, "retrySweeps maxSweeps reached; surfacing failure");
            break;
        }
        sweep += 1;

        // Cooldown floor; stretched to the strongest Retry-After hint when
        // rate limits dominate, capped at 60s to match the rate-limit
        // tracker's backoff ceiling so a hostile hint cannot stall the
        // sweep indefinitely. Clamped to the remaining hold budget so the
        // sleep itself cannot overshoot maxHoldMs; the loop-top check then
        // catches the expired deadline before another sweep starts.
        let cooldown = std::time::Duration::from_millis(sweeps.sweep_cooldown_ms);
        // Deferred routes re-check at the jittered base cadence, not another tier's window.
        let cooldown = retry_after_hint
            .filter(|_| admission_deferred.is_empty())
            .map(|hint| cooldown.max(hint.min(std::time::Duration::from_secs(60))))
            .unwrap_or(cooldown);
        let cooldown = if all_admission_deferred {
            cooldown.mul_f64(rand::random::<f64>().clamp(0.0, 1.0))
        } else {
            cooldown
        };
        let cooldown = match hold_deadline {
            Some(deadline) => {
                cooldown.min(deadline.saturating_duration_since(std::time::Instant::now()))
            }
            None => cooldown,
        };
        // The per-request deadline bounds the re-sweep cooldown too: without
        // this clamp a sweep that crosses the deadline still sleeps the full
        // sweepCooldownMs before the between-tier check can surface it.
        let cooldown = match request_deadline {
            Some(deadline) => {
                cooldown.min(deadline.saturating_duration_since(tokio::time::Instant::now()))
            }
            None => cooldown,
        };
        // Defense in depth: never re-cascade back-to-back, even for a config
        // that slipped a zero sweepCooldownMs past load-time validation.
        let cooldown = cooldown.max(std::time::Duration::from_millis(1));
        tokio::time::sleep(cooldown).await;
        if hold_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            // The clamped cooldown landed on the hold deadline: the loop-top
            // check will surface the failure. Do not count or log a sweep
            // that cannot run.
            continue;
        }
        record_retry_sweep();
        info!(
            sweep,
            cooldown_ms = cooldown.as_millis() as u64,
            held_secs = start.elapsed().as_secs(),
            "All tiers exhausted; holding request open and re-sweeping"
        );
    }

    record_hold_wait(start.elapsed().as_secs_f64());
    if let Some(route) = last_attempted_route.as_deref() {
        state
            .routing_telemetry
            .record_outcome(&ccr_request_id, route, false);
    }
    if (saw_rate_limit || saw_admission_deferral) && !saw_non_rate_limit_failure {
        // A terminal 429 must always carry a Retry-After: the upstream hint
        // when one was seen, otherwise at least the sweep cooldown floor so
        // clients do not hammer an exhausted router immediately.
        let effective_retry_after = retry_after_hint
            .map(|hint| hint.max(std::time::Duration::from_millis(1000)))
            .unwrap_or_else(|| {
                std::time::Duration::from_millis(sweeps.sweep_cooldown_ms.max(1000))
            });
        info!(
            req_id = %ccr_request_id,
            worker_run_id = worker_run_id.as_deref(),
            retry_after = ?effective_retry_after,
            "All candidate tiers exhausted due to rate limits"
        );
        return attach_ccr_request_id(
            &ccr_request_id,
            rate_limit_exhausted_response(
                Some(effective_retry_after),
                &rate_limited_tiers,
                strict_model,
                &deferred_tiers,
                last_attempted_route.as_deref(),
            ),
        );
    }

    // All tiers exhausted due to non-rate-limit failures (5xx, timeouts, etc.).
    error!(
        req_id = %ccr_request_id,
        worker_run_id = worker_run_id.as_deref(),
        tiers = ordered.len(),
        sweeps = sweep + 1,
        "All tiers exhausted"
    );

    if strict_model {
        let response = service_unavailable_response(
            format!("Strict model request for {requested_model} failed; fallback is disabled"),
            "strict_model_unavailable",
            &rate_limited_tiers,
            &deferred_tiers,
            last_attempted_route.as_deref(),
            true,
        );
        return attach_ccr_request_id(&ccr_request_id, response);
    }

    // Server errors take precedence over rate limits for the status code, but
    // the rate-limit breakdown survives in `details` so a mixed failure (one
    // tier 429, another 500) still explains which candidates were exhausted.
    let response = service_unavailable_response(
        format!(
            "All {} backend tier(s) failed after {} attempt(s) across {} sweep(s)",
            ordered.len(),
            total_attempts,
            sweep + 1
        ),
        "service_unavailable",
        &rate_limited_tiers,
        &deferred_tiers,
        last_attempted_route.as_deref(),
        false,
    );
    attach_ccr_request_id(&ccr_request_id, response)
}

// ============================================================================
// Preset Handlers
// ============================================================================

/// List all configured presets.
pub async fn list_presets(State(state): State<AppState>) -> impl IntoResponse {
    let policy = state.policy.load();
    let presets: Vec<_> = policy
        .config
        .presets
        .iter()
        .map(|(name, cfg)| {
            serde_json::json!({
                "name": name,
                "route": cfg.route,
                "max_tokens": cfg.max_tokens,
                "temperature": cfg.temperature,
            })
        })
        .collect();
    Json(presets)
}

/// List available models in OpenAI-compatible format.
///
/// Includes both explicit route IDs (`provider,model`) and raw model IDs,
/// plus every `Router.modelAliases` key so gateway clients (e.g. Claude
/// Code's model discovery, which keeps only ids matching `/claude|anthropic/i`)
/// can see and select aliased routes. Alias entries carry the alias's
/// `display_name`/`description` metadata when configured. This is required by
/// Codex/OpenAI clients that call `GET /v1/models` before first request
/// dispatch.
pub async fn list_models(State(state): State<AppState>) -> impl IntoResponse {
    let policy = state.policy.load();
    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let mut seen = BTreeSet::new();
    let mut data = Vec::new();

    // Alias metadata keyed by alias id; also enriches provider entries whose
    // id collides with an alias.
    let alias_meta: std::collections::BTreeMap<&str, (&Option<String>, &Option<String>)> = policy
        .config
        .router()
        .model_aliases
        .iter()
        .filter_map(|(alias, target)| match target {
            ModelAliasTarget::Detailed {
                display_name,
                description,
                ..
            } => Some((alias.as_str(), (display_name, description))),
            ModelAliasTarget::Route(_) => None,
        })
        .collect();

    // Alias ownership keyed by alias id: when an alias shadows a bare provider
    // model id, the listing must credit the provider the alias routes to, not
    // whichever provider happens to list the colliding model.
    let alias_owner: std::collections::BTreeMap<&str, &str> = policy
        .config
        .router()
        .model_aliases
        .iter()
        .map(|(alias, target)| {
            let route = target.route();
            let owner = route
                .split_once(',')
                .map(|(provider, _)| provider)
                .unwrap_or(route);
            (alias.as_str(), owner)
        })
        .collect();

    let push_entry = |data: &mut Vec<serde_json::Value>,
                      id: &str,
                      owned_by: &str,
                      meta: Option<(&Option<String>, &Option<String>)>| {
        let mut entry = serde_json::json!({
            "id": id,
            "object": "model",
            "created": created,
            "owned_by": owned_by,
        });
        if let Some((display_name, description)) = meta {
            if let Some(name) = display_name {
                entry["display_name"] = serde_json::json!(name);
            }
            if let Some(text) = description {
                entry["description"] = serde_json::json!(text);
            }
        }
        data.push(entry);
    };

    for provider in policy.config.providers() {
        for model in &provider.models {
            let ids = [format!("{},{}", provider.name, model), model.to_string()];
            for id in ids {
                if !seen.insert(id.clone()) {
                    continue;
                }
                let owned_by = alias_owner
                    .get(id.as_str())
                    .copied()
                    .unwrap_or(provider.name.as_str());
                push_entry(
                    &mut data,
                    &id,
                    owned_by,
                    alias_meta.get(id.as_str()).copied(),
                );
            }
        }
    }

    for alias in policy.config.router().model_aliases.keys() {
        if !seen.insert(alias.clone()) {
            continue;
        }
        let owned_by = alias_owner.get(alias.as_str()).copied().unwrap_or(alias);
        push_entry(
            &mut data,
            alias,
            owned_by,
            alias_meta.get(alias.as_str()).copied(),
        );
    }

    Json(serde_json::json!({
        "object": "list",
        "data": data,
        // Codex currently expects a `models` field in `/v1/models` responses.
        // Keep this present for compatibility even when rich model metadata is unavailable.
        "models": []
    }))
}

/// Handle messages via a named preset.
pub async fn handle_preset_messages(
    State(state): State<AppState>,
    Path(preset_name): Path<String>,
    Json(mut request): Json<AnthropicRequest>,
) -> Response {
    let policy = state.policy_snapshot();
    let preset = match policy.config.get_preset(&preset_name) {
        Some(p) => p,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": format!("Preset '{}' not found", preset_name)})),
            )
                .into_response();
        }
    };

    // Apply preset overrides
    if let Some(mt) = preset.max_tokens {
        request.max_tokens = Some(mt);
    }
    if let Some(temp) = preset.temperature {
        request.temperature = Some(temp);
    }

    // Force route to preset's tier
    request.model = preset.route.clone();

    // Thread the already-loaded snapshot so preset lookup and routing share one policy.
    handle_messages_with_policy_and_context(
        state,
        policy,
        HeaderMap::new(),
        request,
        InboundPassthrough::default(),
        None,
    )
    .await
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests;

#[cfg(test)]
mod image_transport_tests;
