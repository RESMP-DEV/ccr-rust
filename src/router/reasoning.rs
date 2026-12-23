// SPDX-License-Identifier: AGPL-3.0-or-later

//! Deterministic, zero-ML per-attempt reasoning-load modulation.
//!
//! Modulates top-level request reasoning controls (`reasoning_effort`,
//! `reasoning.effort`, `output_config.effort`, and `thinking.budget_tokens`)
//! according to the active tier gate's [`ReasoningPolicyConfig`] without ever
//! mutating or stripping historical `thinking`, `redacted_thinking`, or
//! `thought_signature` blocks in `messages`.

use serde_json::{json, Map, Value};
use tracing::info;

use crate::config::{Config, Provider, ProviderProtocol, ReasoningEffort, ReasoningPolicyConfig};
use crate::metrics::{record_reasoning_policy_change, record_reasoning_policy_evaluation};
use crate::quota::QuotaTracker;

use super::compaction::CompactionKind;
use super::selection::{fresh_snapshot, RequestWorkload};
use super::types::{AnthropicRequest, InboundPassthrough};
use chrono::{Datelike, Timelike};

#[derive(Debug, Clone, Copy)]
pub(super) struct ReasoningContext<'a> {
    pub(super) policy: &'a ReasoningPolicyConfig,
    pub(super) workload: RequestWorkload,
    pub(super) interval_remaining_pct: Option<f64>,
    pub(super) attempt_index: usize,
    pub(super) is_hedge: bool,
    pub(super) active_requests: usize,
    pub(super) is_strict: bool,
    pub(super) compaction: CompactionKind,
}

/// Tightest applicable cap for this attempt, with the policy field that set it.
///
/// `compaction_max_effort` is applied only on compaction requests and only
/// when it is `Some`. `None` (JSON `"inherit"` or `null`) means no compaction
/// cap: a compaction request keeps the session's requested effort (still
/// bounded by `max_effort` and the other workload caps). This is an explicit
/// tier-gate decision, not derived from `Provider::effort_in_cache_key`: that
/// flag only describes cache pricing for `x-ccr-cache-economics`, and the
/// default `Some(Low)` is right for most providers. Effort-keyed tiers such as
/// `zai,glm-5.4` opt out with `"compactionMaxEffort": "inherit"` in the tier
/// gate (see `scripts/ccr_fallback_policy.py`), because clamping a compaction
/// request from `medium` to `low` changes the KV-cache key and busts the
/// session's cached prefix.
fn tightest_cap(ctx: &ReasoningContext<'_>) -> Option<(ReasoningEffort, &'static str)> {
    let policy = ctx.policy;
    let candidates = [
        policy.max_effort.map(|cap| (cap, "max_effort")),
        policy
            .compaction_max_effort
            .filter(|_| ctx.compaction.is_compaction())
            .map(|cap| (cap, "compaction")),
        policy
            .tool_continuation_max_effort
            .filter(|_| ctx.workload.is_tool_result_continuation)
            .map(|cap| (cap, "tool_continuation")),
        policy
            .large_prompt_max_effort
            .filter(|_| {
                policy
                    .large_prompt_tokens
                    .is_some_and(|threshold| ctx.workload.prompt_tokens >= threshold)
            })
            .map(|cap| (cap, "large_prompt")),
        policy
            .quota_low_max_effort
            .filter(|_| {
                policy
                    .quota_low_interval_pct
                    .is_some_and(|pct| ctx.interval_remaining_pct.is_some_and(|rem| rem < pct))
            })
            .map(|cap| (cap, "quota_low")),
        policy
            .hedge_max_effort
            .filter(|_| ctx.is_hedge)
            .map(|cap| (cap, "hedge")),
        policy
            .high_concurrency_max_effort
            .filter(|_| {
                policy
                    .high_concurrency_threshold
                    .is_some_and(|threshold| ctx.active_requests >= threshold)
            })
            .map(|cap| (cap, "high_concurrency")),
    ];

    let mut best: Option<(ReasoningEffort, &'static str)> = None;
    for candidate in candidates.into_iter().flatten() {
        if best.is_none_or(|(best_cap, _)| candidate.0 < best_cap) {
            best = Some(candidate);
        }
    }
    best
}

fn protocol_label(protocol: ProviderProtocol) -> &'static str {
    match protocol {
        ProviderProtocol::Openai => "openai",
        ProviderProtocol::Responses => "responses",
        ProviderProtocol::Anthropic => "anthropic",
    }
}

fn effort_label(effort: Option<ReasoningEffort>) -> &'static str {
    match effort {
        None => "absent",
        Some(ReasoningEffort::None) => "none",
        Some(ReasoningEffort::Minimal) => "minimal",
        Some(ReasoningEffort::Low) => "low",
        Some(ReasoningEffort::Medium) => "medium",
        Some(ReasoningEffort::High) => "high",
        Some(ReasoningEffort::Max) => "max",
    }
}

fn client_effort_label(effort: ClientEffort) -> &'static str {
    match effort {
        ClientEffort::Absent => "absent",
        ClientEffort::Known(effort) => effort_label(Some(effort)),
        ClientEffort::Unknown => "unknown",
    }
}

fn attempt_label(attempt_index: usize, is_hedge: bool) -> &'static str {
    if is_hedge {
        "hedge"
    } else if attempt_index > 0 {
        "retry"
    } else {
        "initial"
    }
}

pub(super) fn resolve_target_effort(
    requested: Option<ReasoningEffort>,
    ctx: &ReasoningContext<'_>,
) -> Option<(ReasoningEffort, &'static str)> {
    if ctx.is_strict && ctx.policy.bypass_on_strict {
        return None;
    }

    let mut base = requested.or(ctx.policy.default_effort);
    let mut reason: Option<&'static str> =
        (requested.is_none() && ctx.policy.default_effort.is_some()).then_some("default_effort");

    if let Some((cap, cap_reason)) = tightest_cap(ctx) {
        match base {
            Some(eff) if cap < eff => {
                base = Some(cap);
                reason = Some(cap_reason);
            }
            None => {
                base = Some(cap);
                reason = Some(cap_reason);
            }
            Some(_) => {}
        }
    }

    if ctx.attempt_index > 0 && ctx.policy.retry_step_down > 0 {
        if let Some(eff) = base {
            let steps = ctx
                .policy
                .retry_step_down
                .saturating_mul(u8::try_from(ctx.attempt_index).unwrap_or(u8::MAX));
            let stepped = eff.step_down_preserve_enabled(steps);
            if stepped < eff {
                base = Some(stepped);
                reason = Some("retry_step_down");
            }
        }
    }

    if base == requested {
        return None;
    }

    base.zip(reason)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClientEffort {
    Absent,
    Known(ReasoningEffort),
    Unknown,
}

fn is_thinking_disabled(value: &Value) -> bool {
    value.as_bool() == Some(false)
        || value
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|t| t.eq_ignore_ascii_case("disabled"))
}

fn parse_client_effort(value: Option<&Value>) -> ClientEffort {
    let Some(val) = value.filter(|v| !v.is_null()) else {
        return ClientEffort::Absent;
    };
    match val.as_str().and_then(ReasoningEffort::parse) {
        Some(eff) => ClientEffort::Known(eff),
        None => ClientEffort::Unknown,
    }
}

pub(super) fn client_requested_effort(
    request: &AnthropicRequest,
    passthrough: &InboundPassthrough,
) -> ClientEffort {
    if let Some(native) = passthrough.native_responses.as_ref() {
        let eff = parse_client_effort(native.get("reasoning").and_then(|v| v.get("effort")));
        if eff != ClientEffort::Absent {
            return eff;
        }
    }

    if let Some(chat) = passthrough.openai_chat.as_ref() {
        let eff = parse_client_effort(chat.get("reasoning_effort"));
        if eff != ClientEffort::Absent {
            return eff;
        }
        let eff = parse_client_effort(chat.get("reasoning").and_then(|v| v.get("effort")));
        if eff != ClientEffort::Absent {
            return eff;
        }
        if chat.get("thinking").is_some_and(is_thinking_disabled) {
            return ClientEffort::Known(ReasoningEffort::None);
        }
    }

    let oc_eff = parse_client_effort(
        request
            .output_config
            .as_ref()
            .and_then(|oc| oc.get("effort")),
    );
    if oc_eff != ClientEffort::Absent {
        return oc_eff;
    }
    let extra_eff = parse_client_effort(request.extra.get("reasoning_effort"));
    if extra_eff != ClientEffort::Absent {
        return extra_eff;
    }
    let extra_nested =
        parse_client_effort(request.extra.get("reasoning").and_then(|v| v.get("effort")));
    if extra_nested != ClientEffort::Absent {
        return extra_nested;
    }

    if request.thinking.as_ref().is_some_and(is_thinking_disabled) {
        return ClientEffort::Known(ReasoningEffort::None);
    }

    ClientEffort::Absent
}

fn clamp_thinking_budget(obj: &mut Map<String, Value>, budget_cap: u64) -> bool {
    let max_tokens_u64 = obj
        .get("max_tokens")
        .or_else(|| obj.get("max_completion_tokens"))
        .and_then(Value::as_u64);
    let Some(thinking_obj) = obj.get_mut("thinking").and_then(Value::as_object_mut) else {
        return false;
    };
    if thinking_obj.get("type").and_then(Value::as_str) != Some("enabled") {
        return false;
    }
    let Some(existing) = thinking_obj.get("budget_tokens").and_then(Value::as_u64) else {
        return false;
    };
    let mut clamped = existing.min(budget_cap);
    if let Some(max_tok) = max_tokens_u64 {
        if max_tok <= 1024 {
            return false;
        }
        clamped = clamped.min(max_tok - 1);
    }
    if clamped < 1024 || clamped >= existing {
        return false;
    }
    thinking_obj.insert("budget_tokens".to_string(), Value::from(clamped));
    true
}

fn ensure_object_mut<'a>(
    parent: &'a mut Map<String, Value>,
    key: &str,
) -> &'a mut Map<String, Value> {
    let entry = parent
        .entry(key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    entry.as_object_mut().expect("ensured JSON object")
}

fn is_minimax_m3_attempt(provider: &Provider, body: &Value) -> bool {
    crate::transform::minimax::is_minimax_provider_name(&provider.name, &provider.api_base_url)
        && body
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(crate::transform::minimax::is_m3_model)
}

/// MiniMax M3 rejects `thinking.type: disabled` and reasoning effort `none`
/// with HTTP 400 error 2013. Keep adaptive thinking and clamp any disabled
/// effort to `low`.
fn normalize_minimax_m3_reasoning(obj: &mut Map<String, Value>) -> bool {
    let mut changed = false;
    let thinking_disabled = obj.get("thinking").is_none_or(is_thinking_disabled);
    if thinking_disabled {
        obj.insert("thinking".to_string(), json!({ "type": "adaptive" }));
        changed = true;
    }

    let clamp_none = |obj: &mut Map<String, Value>, key: &str| {
        if obj
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|effort| effort.eq_ignore_ascii_case("none"))
        {
            obj.insert(key.to_string(), Value::String("low".to_string()));
            true
        } else {
            false
        }
    };

    changed |= clamp_none(obj, "reasoning_effort");
    if let Some(reasoning) = obj.get_mut("reasoning").and_then(Value::as_object_mut) {
        changed |= clamp_none(reasoning, "effort");
    }
    if let Some(output_config) = obj.get_mut("output_config").and_then(Value::as_object_mut) {
        changed |= clamp_none(output_config, "effort");
    }
    changed
}

fn sanitize_minimax_m3_body(provider: &Provider, body: &mut Value) -> bool {
    if !is_minimax_m3_attempt(provider, body) {
        return false;
    }
    body.as_object_mut()
        .is_some_and(normalize_minimax_m3_reasoning)
}

pub(super) fn apply_reasoning_policy(
    provider: &Provider,
    tier: &str,
    body: &mut Value,
    client_requested: ClientEffort,
    ctx: &ReasoningContext<'_>,
) -> bool {
    if ctx.is_strict && ctx.policy.bypass_on_strict {
        record_reasoning_policy_evaluation(
            tier,
            protocol_label(provider.protocol),
            "skipped",
            "strict_bypass",
            client_effort_label(client_requested),
            "unchanged",
            attempt_label(ctx.attempt_index, ctx.is_hedge),
            ctx.compaction.as_label(),
        );
        return sanitize_minimax_m3_body(provider, body);
    }
    let minimax_m3 = is_minimax_m3_attempt(provider, body);
    let Some(obj) = body.as_object_mut() else {
        record_reasoning_policy_evaluation(
            tier,
            protocol_label(provider.protocol),
            "skipped",
            "request_body_invalid",
            client_effort_label(client_requested),
            "unchanged",
            attempt_label(ctx.attempt_index, ctx.is_hedge),
            ctx.compaction.as_label(),
        );
        return false;
    };
    if minimax_m3 {
        normalize_minimax_m3_reasoning(obj);
    }

    let (skip_client_unknown, client_known) = match client_requested {
        ClientEffort::Absent => (false, None),
        ClientEffort::Known(eff) => (false, Some(eff)),
        ClientEffort::Unknown => (true, None),
    };
    let skip_effort = provider.force_reasoning_effort.is_some() || skip_client_unknown;
    let effort_skip_reason = if provider.force_reasoning_effort.is_some() {
        Some("provider_forced")
    } else if skip_client_unknown {
        Some("client_unknown_preserved")
    } else {
        None
    };
    let mut requested_effort: Option<ReasoningEffort> = None;
    let mut effective_effort: Option<ReasoningEffort> = None;
    let mut reason: Option<&'static str> = None;
    let mut effort_changed = false;
    let mut budget_clamped = false;
    let mut thinking_disabled = false;

    match provider.protocol {
        ProviderProtocol::Openai => {
            if !skip_effort {
                requested_effort = client_known;
                if let Some((eff, why)) = resolve_target_effort(requested_effort, ctx) {
                    let eff = if minimax_m3 && eff == ReasoningEffort::None {
                        ReasoningEffort::Low
                    } else {
                        eff
                    };
                    let wire =
                        eff.as_openai_str(super::dispatch::is_gemini_openai_endpoint(provider));
                    obj.insert(
                        "reasoning_effort".to_string(),
                        Value::String(wire.to_string()),
                    );
                    effective_effort = Some(eff);
                    reason = Some(why);
                    effort_changed = true;
                }
            }

            if !provider.force_adaptive_thinking
                && obj.get("thinking").is_some_and(Value::is_object)
            {
                let target_effort = effective_effort.or(requested_effort);
                if target_effort == Some(ReasoningEffort::None) && !minimax_m3 {
                    let disabled = json!({ "type": "disabled" });
                    if obj.get("thinking") != Some(&disabled) {
                        obj.insert("thinking".to_string(), disabled);
                        thinking_disabled = true;
                    }
                } else if let Some(budget_cap) = ctx.policy.max_thinking_budget_tokens {
                    budget_clamped = clamp_thinking_budget(obj, budget_cap);
                }
            }
        }
        ProviderProtocol::Responses => {
            if !skip_effort {
                requested_effort = client_known;
                if let Some((eff, why)) = resolve_target_effort(requested_effort, ctx) {
                    let eff = if minimax_m3 && eff == ReasoningEffort::None {
                        ReasoningEffort::Low
                    } else {
                        eff
                    };
                    let reasoning_obj = ensure_object_mut(obj, "reasoning");
                    reasoning_obj.insert(
                        "effort".to_string(),
                        Value::String(eff.as_canonical_str().to_string()),
                    );
                    effective_effort = Some(eff);
                    reason = Some(why);
                    effort_changed = true;
                }
            }
        }
        ProviderProtocol::Anthropic => {
            if !skip_effort {
                requested_effort = client_known;
                if requested_effort.is_none()
                    && obj.get("thinking").is_some_and(is_thinking_disabled)
                {
                    requested_effort = Some(ReasoningEffort::None);
                }
                if let Some((eff, why)) = resolve_target_effort(requested_effort, ctx) {
                    if eff == ReasoningEffort::None
                        && !provider.force_adaptive_thinking
                        && !minimax_m3
                    {
                        obj.insert("thinking".to_string(), json!({ "type": "disabled" }));
                        if let Some(Value::Object(oc_obj)) = obj.get_mut("output_config") {
                            oc_obj.remove("effort");
                            if oc_obj.is_empty() {
                                obj.remove("output_config");
                            }
                        }
                        effective_effort = Some(eff);
                        reason = Some(why);
                        effort_changed = true;
                    } else if minimax_m3 && eff == ReasoningEffort::None {
                        obj.insert("thinking".to_string(), json!({ "type": "adaptive" }));
                        let oc_obj = ensure_object_mut(obj, "output_config");
                        oc_obj.insert("effort".to_string(), Value::String("low".to_string()));
                        effective_effort = Some(ReasoningEffort::Low);
                        reason = Some(why);
                        effort_changed = true;
                    } else if let Some(wire) = eff
                        .as_anthropic_str()
                        .or_else(|| (minimax_m3 && eff == ReasoningEffort::None).then_some("low"))
                    {
                        let oc_obj = ensure_object_mut(obj, "output_config");
                        oc_obj.insert("effort".to_string(), Value::String(wire.to_string()));
                        effective_effort = Some(eff);
                        reason = Some(why);
                        effort_changed = true;
                    }
                }
            }

            if let Some(budget_cap) = ctx.policy.max_thinking_budget_tokens {
                if !provider.force_adaptive_thinking {
                    budget_clamped = clamp_thinking_budget(obj, budget_cap);
                }
            }
        }
    }

    let changed = effort_changed || budget_clamped || thinking_disabled;
    let protocol = protocol_label(provider.protocol);
    let attempt = attempt_label(ctx.attempt_index, ctx.is_hedge);
    let request_kind = ctx.compaction.as_label();
    let reason_label = reason
        .or(thinking_disabled.then_some("thinking_disabled"))
        .or(effort_skip_reason)
        .or(budget_clamped.then_some("budget_cap"))
        .unwrap_or("unchanged");
    let outcome = if changed { "applied" } else { "unchanged" };
    let effective_label = if effort_changed {
        effort_label(effective_effort)
    } else {
        "unchanged"
    };

    record_reasoning_policy_evaluation(
        tier,
        protocol,
        outcome,
        reason_label,
        client_effort_label(client_requested),
        effective_label,
        attempt,
        request_kind,
    );
    if effort_changed {
        record_reasoning_policy_change(tier, protocol, "effort", reason_label, request_kind);
    }
    if budget_clamped {
        record_reasoning_policy_change(tier, protocol, "budget", "budget_cap", request_kind);
    }
    if thinking_disabled {
        record_reasoning_policy_change(
            tier,
            protocol,
            "thinking",
            "thinking_disabled",
            request_kind,
        );
    }

    if changed {
        info!(
            tier = %tier,
            protocol = ?provider.protocol,
            requested_effort = client_effort_label(client_requested),
            effective_effort = effective_label,
            reason = reason_label,
            budget_clamped,
            request_kind,
            attempt,
            outcome,
            "Modulated reasoning policy for upstream attempt"
        );
    }
    changed
}

#[allow(clippy::too_many_arguments)]
pub(super) fn modulate_attempt_request(
    config: &Config,
    provider: &Provider,
    tier: &str,
    request: &AnthropicRequest,
    passthrough: &InboundPassthrough,
    body: &mut Value,
    workload: RequestWorkload,
    quota_tracker: &QuotaTracker,
    attempt_index: usize,
    is_hedge: bool,
    active_requests: usize,
    is_strict: bool,
    compaction: CompactionKind,
) -> bool {
    let requested = client_requested_effort(request, passthrough);
    let protocol = protocol_label(provider.protocol);
    let attempt = attempt_label(attempt_index, is_hedge);
    let request_kind = compaction.as_label();
    let requested_label = client_effort_label(requested);
    let Some(gate) = config.router().tier_gates.get(tier) else {
        record_reasoning_policy_evaluation(
            tier,
            protocol,
            "skipped",
            "tier_gate_missing",
            requested_label,
            "unchanged",
            attempt,
            request_kind,
        );
        return sanitize_minimax_m3_body(provider, body);
    };
    let now = chrono::Utc::now();
    let eff = gate.effective_at_utc_datetime(now.weekday(), u8::try_from(now.hour()).unwrap_or(0));
    let Some(policy) = eff.reasoning_policy.as_ref() else {
        record_reasoning_policy_evaluation(
            tier,
            protocol,
            "skipped",
            "policy_disabled",
            requested_label,
            "unchanged",
            attempt,
            request_kind,
        );
        return sanitize_minimax_m3_body(provider, body);
    };
    if is_strict && policy.bypass_on_strict {
        record_reasoning_policy_evaluation(
            tier,
            protocol,
            "skipped",
            "strict_bypass",
            requested_label,
            "unchanged",
            attempt,
            request_kind,
        );
        return sanitize_minimax_m3_body(provider, body);
    }
    let interval_remaining_pct = if policy.quota_low_interval_pct.is_some() {
        fresh_snapshot(config, quota_tracker, eff.quota_source)
            .and_then(|snap| snap.interval_remaining_pct)
    } else {
        None
    };
    let ctx = ReasoningContext {
        policy,
        workload,
        interval_remaining_pct,
        attempt_index,
        is_hedge,
        active_requests,
        is_strict,
        compaction,
    };
    apply_reasoning_policy(provider, tier, body, requested, &ctx)
}

#[cfg(test)]
#[path = "reasoning_tests.rs"]
mod tests;
