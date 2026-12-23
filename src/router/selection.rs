// SPDX-License-Identifier: AGPL-3.0-or-later

//! Candidate selection for one request.
//!
//! This is the single place that turns the configured tier chain plus the
//! client's resolved model into the ordered candidate list. Strict requests
//! collapse to one route here; ordinary direct pins are reordered but retain
//! the rest of the chain as fallback. Configured `Router.tierGates` then
//! filters ineligible candidates (prompt size or quota reserve floors) while
//! always failing open on missing/stale quota snapshots or all-gated-out sets.

use std::time::Duration;

use chrono::{Datelike, Timelike};
use serde_json::Value;
use tracing::{debug, info, warn};

use crate::config::{Config, EffectiveTierGate, TierGateConfig};
use crate::quota::{QuotaSnapshot, QuotaTracker};
use crate::routing::EwmaTracker;

use super::routing_telemetry::RoutingTelemetry;
use super::strict_model::ResolvedModel;
use super::AnthropicRequest;

#[cfg(feature = "gp")]
pub(super) fn gp_request_features(
    request: &AnthropicRequest,
) -> crate::gp_router::GpRequestFeaturesInput<'_> {
    let mut prompt_chars = request
        .messages
        .iter()
        .map(|message| message.content.to_string().len())
        .sum::<usize>();
    if let Some(system) = request.system.as_ref() {
        prompt_chars = prompt_chars.saturating_add(system.to_string().len());
    }
    crate::gp_router::GpRequestFeaturesInput {
        max_tokens: request.max_tokens,
        system: request.system.as_ref(),
        message_count: request.messages.len(),
        prompt_chars,
        tool_count: request.tools.as_ref().map_or(0, Vec::len),
        has_tool_role: request
            .messages
            .iter()
            .any(|message| message.role == "tool"),
        stream: request.stream.unwrap_or(false),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct RequestWorkload {
    pub prompt_tokens: u64,
    pub message_count: usize,
    pub is_tool_result_continuation: bool,
    pub has_thinking: bool,
    pub has_images: bool,
}

fn block_has_image(block: &Value) -> bool {
    match block.get("type").and_then(Value::as_str) {
        Some("image" | "image_url") => true,
        Some("tool_result") => block
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|nested| nested.iter().any(block_has_image)),
        _ => false,
    }
}

fn effort_is_enabled(raw: Option<&Value>) -> bool {
    raw.and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|effort| {
            !effort.is_empty()
                && !effort.eq_ignore_ascii_case("none")
                && !effort.eq_ignore_ascii_case("off")
                && !effort.eq_ignore_ascii_case("disabled")
        })
}

impl RequestWorkload {
    pub(super) fn from_request(request: &AnthropicRequest, prompt_tokens: u64) -> Self {
        let is_tool_result_continuation = match request.messages.last() {
            Some(last) if last.role == "tool" => true,
            Some(last) if matches!(last.role.as_str(), "user" | "human") => {
                last.content.as_array().is_some_and(|blocks| {
                    let mut has_tool_result = false;
                    let all_allowed = blocks.iter().all(|block| {
                        match block.get("type").and_then(Value::as_str) {
                            Some("tool_result") => {
                                has_tool_result = true;
                                true
                            }
                            Some("text") => block
                                .get("text")
                                .and_then(Value::as_str)
                                .is_some_and(|t| t.trim().is_empty()),
                            _ => false,
                        }
                    });
                    has_tool_result && all_allowed
                })
            }
            _ => false,
        };

        let thinking_enabled = request.thinking.as_ref().is_some_and(|v| {
            v.as_bool() == Some(true)
                || v.get("type")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .is_some_and(|t| {
                        t.eq_ignore_ascii_case("enabled") || t.eq_ignore_ascii_case("adaptive")
                    })
        });
        let effort_enabled =
            effort_is_enabled(request.output_config.as_ref().and_then(|v| v.get("effort")))
                || effort_is_enabled(request.extra.get("reasoning_effort"))
                || effort_is_enabled(request.extra.get("reasoning").and_then(|v| v.get("effort")));

        let has_images = request
            .system
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|blocks| blocks.iter().any(block_has_image))
            || request.messages.iter().any(|message| {
                message
                    .content
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(block_has_image))
            });

        Self {
            prompt_tokens,
            message_count: request.messages.len(),
            is_tool_result_continuation,
            has_thinking: thinking_enabled || effort_enabled,
            has_images,
        }
    }
}

pub(super) fn sticky_conversation_key(request: &AnthropicRequest) -> Option<String> {
    let first_user = request
        .messages
        .iter()
        .find(|message| message.role == "user")
        .map(|message| crate::stickiness::ConversationMessageRef {
            role: &message.role,
            content: &message.content,
            tool_call_id: message.tool_call_id.as_deref(),
        });
    crate::stickiness::StickySessionTracker::conversation_key_from_parts(
        request.system.as_ref(),
        first_user.as_ref(),
    )
}

fn effective_gate(
    gate: &TierGateConfig,
    utc_hour: u8,
    weekday: Option<chrono::Weekday>,
) -> EffectiveTierGate<'_> {
    match weekday {
        Some(weekday) => gate.effective_at_utc_datetime(weekday, utc_hour),
        None => gate.effective_at_utc_hour(utc_hour),
    }
}

pub(super) fn tapered_interval_floor(
    base_floor: f64,
    reset_floor: f64,
    remains_ms: Option<u64>,
    taper_window_ms: Option<u64>,
) -> f64 {
    match (taper_window_ms, remains_ms) {
        (Some(win), Some(rem)) if win > 0 && rem < win => {
            let frac = (rem as f64) / (win as f64);
            let lo = reset_floor.min(base_floor);
            lo + (base_floor - lo) * frac
        }
        _ => base_floor,
    }
}

const DEFAULT_PROMPT_EXPANSION_MIN_WEEKLY_PCT: f64 = 50.0;

pub(super) fn effective_max_prompt_tokens(
    eff: &EffectiveTierGate<'_>,
    snapshot: Option<&QuotaSnapshot>,
) -> Option<u64> {
    let base = eff.max_prompt_tokens?;
    let Some(full) = eff.max_prompt_tokens_at_full_quota.filter(|&f| f > base) else {
        return Some(base);
    };
    let Some(snap) = snapshot else {
        return Some(base);
    };
    let Some(rem) = snap.interval_remaining_pct else {
        return Some(base);
    };
    let weekly_guard = eff
        .promote_min_weekly_remaining_pct
        .or(eff.min_weekly_remaining_pct)
        .unwrap_or(DEFAULT_PROMPT_EXPANSION_MIN_WEEKLY_PCT);
    if !snap.weekly_remaining_pct.is_some_and(|w| w >= weekly_guard) {
        return Some(base);
    }
    let floor = eff.min_interval_remaining_pct.unwrap_or(0.0).min(99.9);
    let frac = ((rem - floor) / (100.0 - floor)).clamp(0.0, 1.0);
    let scaled = base as f64 + ((full - base) as f64) * frac;
    Some((scaled.round() as u64).clamp(base, full))
}

pub(super) fn fresh_snapshot(
    config: &Config,
    quota_tracker: &QuotaTracker,
    quota_source: Option<&str>,
) -> Option<QuotaSnapshot> {
    let src_name = quota_source?;
    let src_cfg = config.router().quota_sources.get(src_name)?;
    let stale_after = Duration::from_millis(src_cfg.stale_after_ms);
    quota_tracker.snapshot_if_fresh(src_name, stale_after)
}

fn gate_allows_candidate(
    tier: &str,
    eff: &EffectiveTierGate<'_>,
    workload: RequestWorkload,
    snapshot: Option<&QuotaSnapshot>,
) -> bool {
    if let Some(min_tokens) = eff.min_prompt_tokens {
        if workload.prompt_tokens < min_tokens {
            info!(
                tier = %tier,
                prompt_tokens = workload.prompt_tokens,
                min_prompt_tokens = min_tokens,
                "Tier gated out by minPromptTokens"
            );
            return false;
        }
    }
    if let Some(max_msgs) = eff.max_message_count {
        if workload.message_count > max_msgs {
            info!(
                tier = %tier,
                message_count = workload.message_count,
                max_message_count = max_msgs,
                "Tier gated out by maxMessageCount"
            );
            return false;
        }
    }
    if eff.exclude_tool_continuations && workload.is_tool_result_continuation {
        info!(
            tier = %tier,
            "Tier gated out by excludeToolContinuations"
        );
        return false;
    }
    if eff.require_thinking && !workload.has_thinking {
        info!(
            tier = %tier,
            "Tier gated out by requireThinking"
        );
        return false;
    }
    if eff.exclude_images && workload.has_images {
        info!(
            tier = %tier,
            "Tier gated out by excludeImages"
        );
        return false;
    }

    if let Some(max_tokens) = effective_max_prompt_tokens(eff, snapshot) {
        if workload.prompt_tokens > max_tokens {
            info!(
                tier = %tier,
                prompt_tokens = workload.prompt_tokens,
                max_prompt_tokens = max_tokens,
                "Tier gated out by maxPromptTokens"
            );
            return false;
        }
    }

    if let Some(snapshot) = snapshot {
        let src_name = eff.quota_source.unwrap_or_default();
        if let Some(base_floor) = eff.min_interval_remaining_pct {
            let floor = tapered_interval_floor(
                base_floor,
                eff.min_interval_remaining_pct_at_reset.unwrap_or(0.0),
                snapshot.effective_interval_remains_ms(),
                eff.interval_reset_taper_window_ms,
            );
            if let Some(remaining) = snapshot.interval_remaining_pct {
                if remaining < floor {
                    info!(
                        tier = %tier,
                        quota_source = %src_name,
                        interval_remaining_pct = remaining,
                        min_interval_remaining_pct = floor,
                        "Tier gated out by interval quota reserve floor"
                    );
                    return false;
                }
            }
        }
        if let Some(floor) = eff.min_weekly_remaining_pct {
            if let Some(remaining) = snapshot.weekly_remaining_pct {
                if remaining < floor {
                    info!(
                        tier = %tier,
                        quota_source = %src_name,
                        weekly_remaining_pct = remaining,
                        min_weekly_remaining_pct = floor,
                        "Tier gated out by weekly quota reserve floor"
                    );
                    return false;
                }
            }
        }
    }

    true
}

/// Minimum denominator (15 minutes) when computing 5-hour window burn-down
/// urgency (`remaining_pct / remaining_hours`), avoiding spikes in the final
/// seconds before rollover.
const MIN_URGENCY_WINDOW_MS: u64 = 15 * 60 * 1000;

/// Evaluate whether a surviving tier should be promoted ahead of `Router.default`.
///
/// When `promoteMinIntervalRemainingPct`, `promoteMinWeeklyRemainingPct`, or
/// `promoteMinUrgencyPctPerHour` is configured, promotion fails closed on
/// missing or stale quota snapshots so stale telemetry never promotes a tier
/// blindly.
fn gate_allows_promotion(eff: &EffectiveTierGate<'_>, snapshot: Option<&QuotaSnapshot>) -> bool {
    if !eff.promote_to_front {
        return false;
    }
    if eff.promote_min_interval_remaining_pct.is_none()
        && eff.promote_min_weekly_remaining_pct.is_none()
        && eff.promote_min_urgency_pct_per_hour.is_none()
    {
        return true;
    }
    let Some(snapshot) = snapshot else {
        return false;
    };
    if let Some(promote_floor) = eff.promote_min_interval_remaining_pct {
        let reset_floor = eff.min_interval_remaining_pct_at_reset.unwrap_or(0.0);
        let floor = tapered_interval_floor(
            promote_floor,
            reset_floor,
            snapshot.effective_interval_remains_ms(),
            eff.interval_reset_taper_window_ms,
        );
        if !snapshot
            .interval_remaining_pct
            .is_some_and(|rem| rem >= floor)
        {
            return false;
        }
    }
    if let Some(promote_weekly) = eff.promote_min_weekly_remaining_pct {
        if !snapshot
            .weekly_remaining_pct
            .is_some_and(|rem| rem >= promote_weekly)
        {
            return false;
        }
    }
    if let Some(min_urgency) = eff.promote_min_urgency_pct_per_hour {
        let (Some(rem_pct), Some(remains_ms)) = (
            snapshot.interval_remaining_pct,
            snapshot.effective_interval_remains_ms(),
        ) else {
            return false;
        };
        if remains_ms == 0 {
            return false;
        }
        let hours_left = (remains_ms.max(MIN_URGENCY_WINDOW_MS) as f64) / 3_600_000.0;
        let urgency_pct_per_hour = rem_pct / hours_left;
        if urgency_pct_per_hour < min_urgency {
            return false;
        }
    }
    true
}

/// Evaluate candidate retention and promotion against a single captured snapshot
/// so concurrent quota polls cannot cause a torn read between filtering and
/// promotion.
fn evaluate_tier_gate_snapshot(
    tier: &str,
    eff: &EffectiveTierGate<'_>,
    workload: RequestWorkload,
    bypassed: bool,
    snapshot: Option<&QuotaSnapshot>,
) -> (bool, bool) {
    let allowed = bypassed || gate_allows_candidate(tier, eff, workload, snapshot);
    let promote = allowed && gate_allows_promotion(eff, snapshot);
    (allowed, promote)
}

/// Build the ordered candidate list and the pinned-prefix length.
#[cfg(test)]
pub(super) fn candidate_order(
    config: &Config,
    ewma_tracker: &EwmaTracker,
    quota_tracker: &QuotaTracker,
    tiers: &[String],
    resolved_model: &ResolvedModel,
    workload: RequestWorkload,
) -> (Vec<(String, String)>, usize) {
    candidate_order_with_telemetry(
        config,
        ewma_tracker,
        quota_tracker,
        tiers,
        resolved_model,
        workload,
        None,
    )
}

/// Friendly aliases (no `,` in `client_model`, e.g. `ccr-primary`) that
/// resolve to `Router.default` may be dynamically reordered across slot 0,
/// while explicit `provider,model` pins and `X-CCR-Strict` remain pinned.
pub(super) fn dynamic_pinned_prefix_len(
    config: &Config,
    resolved_model: &ResolvedModel,
    ordered: &[(String, String)],
    pinned_prefix_len: usize,
) -> usize {
    if resolved_model.strict.is_none()
        && !resolved_model.client_model.contains(',')
        && pinned_prefix_len == 1
        && ordered
            .first()
            .is_some_and(|(tier, _)| tier == &config.router().default)
    {
        0
    } else {
        pinned_prefix_len
    }
}

/// [`candidate_order`] with an optional telemetry sink for gated-out tiers.
pub(super) fn candidate_order_with_telemetry(
    config: &Config,
    ewma_tracker: &EwmaTracker,
    quota_tracker: &QuotaTracker,
    tiers: &[String],
    resolved_model: &ResolvedModel,
    workload: RequestWorkload,
    telemetry: Option<&RoutingTelemetry>,
) -> (Vec<(String, String)>, usize) {
    let now = chrono::Utc::now();
    candidate_order_at_utc_datetime(
        config,
        ewma_tracker,
        quota_tracker,
        tiers,
        resolved_model,
        workload,
        Some(now.weekday()),
        u8::try_from(now.hour()).unwrap_or(0),
        telemetry,
    )
}

#[cfg(test)]
pub(super) fn candidate_order_at_utc_hour(
    config: &Config,
    ewma_tracker: &EwmaTracker,
    quota_tracker: &QuotaTracker,
    tiers: &[String],
    resolved_model: &ResolvedModel,
    workload: RequestWorkload,
    utc_hour: u8,
) -> (Vec<(String, String)>, usize) {
    candidate_order_at_utc_datetime(
        config,
        ewma_tracker,
        quota_tracker,
        tiers,
        resolved_model,
        workload,
        None,
        utc_hour,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn candidate_order_at_utc_datetime(
    config: &Config,
    ewma_tracker: &EwmaTracker,
    quota_tracker: &QuotaTracker,
    tiers: &[String],
    resolved_model: &ResolvedModel,
    workload: RequestWorkload,
    weekday: Option<chrono::Weekday>,
    utc_hour: u8,
    telemetry: Option<&RoutingTelemetry>,
) -> (Vec<(String, String)>, usize) {
    let strict_model = resolved_model.strict.is_some();

    // strictTierOrder keeps the configured tier list as a strict preference
    // chain (first tier serves unless it fails, then the next in order)
    // instead of EWMA-weighted reordering, which redistributes traffic by
    // measured latency and shuffles equal/unmeasured tiers — fine for
    // load-balanced peers, wrong for a deliberate quality-ordered fallback
    // chain where a faster cheap model must not preempt a preferred one.
    let mut ordered = if strict_model {
        Vec::new()
    } else if config.router().strict_tier_order {
        let strict_order: Vec<(String, String)> = tiers
            .iter()
            .map(|t| (t.clone(), config.backend_abbreviation_with_config(t)))
            .collect();
        debug!(order = ?strict_order.iter().map(|(_, name)| name.clone()).collect::<Vec<_>>(), "tier routing order (strict)");
        strict_order
    } else {
        ewma_tracker.sort_tiers_with_config(tiers, config)
    };
    let mut pinned_prefix_len = 0_usize;

    if let Some(strict_route) = resolved_model.strict.clone() {
        // Exact-model contract: one candidate, no chain. Same-tier retries
        // and retry sweeps still apply, but no other provider or model can
        // answer this request.
        ordered = vec![(strict_route.route, strict_route.tier_name)];
        pinned_prefix_len = 1;
        info!(
            requested_model = %resolved_model.requested_model,
            "Strict model routing: fallback disabled"
        );
    } else if !config.router().ignore_direct && resolved_model.requested_model.contains(',') {
        // Explicit provider,model - find matching tier and prioritize it
        if let Some(pos) = ordered
            .iter()
            .position(|(tier, _)| tier == &resolved_model.requested_model)
        {
            // Move the requested tier to the front
            let target = ordered.remove(pos);
            ordered.insert(0, target);
            pinned_prefix_len = pinned_prefix_len.max(1);
            info!(
                "Direct routing: {} moved to front",
                resolved_model.requested_model
            );
        } else {
            // Requested model not in tiers - try it directly as a single-tier request
            let tier_name =
                config.backend_abbreviation_with_config(&resolved_model.requested_model);
            ordered = vec![(resolved_model.requested_model.clone(), tier_name)];
            pinned_prefix_len = pinned_prefix_len.max(1);
            info!(
                "Direct routing: {} (not in tier list)",
                resolved_model.requested_model
            );
        }
    } else if config.router().ignore_direct && resolved_model.requested_model.contains(',') {
        info!(
            "Ignoring direct routing request for {} (ignoreDirect=true)",
            resolved_model.requested_model
        );
    }

    let tier_gates = &config.router().tier_gates;
    if tier_gates.is_empty() || ordered.is_empty() {
        return (ordered, pinned_prefix_len);
    }

    let original_ordered = ordered.clone();
    let original_pinned_prefix_len = pinned_prefix_len;

    let mut surviving = Vec::with_capacity(ordered.len());
    let mut surviving_pinned_prefix_len = 0_usize;

    for (idx, (tier, tier_name)) in ordered.into_iter().enumerate() {
        let (keep, promote) = match tier_gates.get(&tier) {
            None => (true, false),
            Some(gate) => {
                let eff = effective_gate(gate, utc_hour, weekday);
                let snapshot = fresh_snapshot(config, quota_tracker, eff.quota_source);
                let bypassed = (strict_model && eff.bypass_on_strict)
                    || (!strict_model && idx < pinned_prefix_len && eff.bypass_on_direct);
                evaluate_tier_gate_snapshot(&tier, &eff, workload, bypassed, snapshot.as_ref())
            }
        };
        if keep {
            if idx < pinned_prefix_len {
                surviving_pinned_prefix_len += 1;
            }
            surviving.push((tier, tier_name, promote));
        } else if let Some(telemetry) = telemetry {
            telemetry.record_gated_out(&tier);
        }
    }

    if surviving.is_empty() {
        warn!(
            prompt_tokens = workload.prompt_tokens,
            "All candidate tiers were gated out; failing open with original candidate order"
        );
        return (original_ordered, original_pinned_prefix_len);
    }

    // Friendly aliases (no `,` in `client_model`, e.g. `ccr-primary` or
    // `glm-5.4`) that resolve to the default primary tier may be preempted by
    // `promoteToFront`, while explicit `provider,model` direct pins stay pinned.
    let aliased_to_default = !resolved_model.client_model.contains(',')
        && surviving_pinned_prefix_len == 1
        && surviving
            .first()
            .is_some_and(|(tier, _, _)| tier == &config.router().default);
    let ordered_surviving =
        if !strict_model && (surviving_pinned_prefix_len == 0 || aliased_to_default) {
            let (promoted, rest): (Vec<_>, Vec<_>) =
                surviving.into_iter().partition(|(_, _, promote)| *promote);
            if !promoted.is_empty() && aliased_to_default {
                surviving_pinned_prefix_len = promoted.len();
            }
            promoted
                .into_iter()
                .chain(rest)
                .map(|(tier, tier_name, _)| (tier, tier_name))
                .collect()
        } else {
            surviving
                .into_iter()
                .map(|(tier, tier_name, _)| (tier, tier_name))
                .collect()
        };

    (ordered_surviving, surviving_pinned_prefix_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::QuotaSnapshot;
    use crate::router::strict_model::StrictRoute;
    use serde_json::json;
    use std::time::Instant;

    fn load_test_config(router: serde_json::Value) -> Config {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let payload = json!({
            "Providers": [
                {
                    "name": "zai",
                    "api_base_url": "https://api.z.ai/api/v1",
                    "api_key": "zai-key",
                    "models": ["glm-5.4"]
                },
                {
                    "name": "minimax",
                    "api_base_url": "https://api.minimax.io/v1",
                    "api_key": "minimax-key",
                    "models": ["MiniMax-M4", "MiniMax-M3.1-Flash"]
                }
            ],
            "Router": router
        });
        std::fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();
        Config::from_file(path.to_str().unwrap()).expect("valid test config")
    }

    fn base_router(tier_gates: serde_json::Value) -> serde_json::Value {
        json!({
            "default": "zai,glm-5.4",
            "strictTierOrder": true,
            "tiers": [
                "zai,glm-5.4",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash"
            ],
            "quotaSources": {
                "minimax_plan": {
                    "kind": "file_snapshot",
                    "snapshotFile": "/tmp/minimax-quota.json",
                    "pollIntervalMs": 1000,
                    "staleAfterMs": 60000
                }
            },
            "tierGates": tier_gates
        })
    }

    fn unpinned_model() -> ResolvedModel {
        ResolvedModel {
            client_model: "claude-sonnet-4-6".to_string(),
            requested_model: "claude-sonnet-4-6".to_string(),
            strict: None,
        }
    }

    fn workload_tokens(prompt_tokens: u64) -> RequestWorkload {
        RequestWorkload {
            prompt_tokens,
            message_count: 1,
            ..Default::default()
        }
    }

    #[test]
    fn candidate_order_reports_gated_out_tiers_to_telemetry() {
        let config = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {"maxPromptTokens": 1}
        })));
        let tiers = config.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();
        let telemetry = super::RoutingTelemetry::new();

        let (order, _) = candidate_order_with_telemetry(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(10),
            Some(&telemetry),
        );
        assert!(!order.iter().any(|(tier, _)| tier == "minimax,MiniMax-M4"));
        let counters = telemetry.counters_snapshot();
        assert_eq!(counters["minimax,MiniMax-M4"].gated_out, 1);
    }

    fn make_request(
        messages: Vec<crate::router::types::Message>,
        thinking: Option<Value>,
        output_config: Option<Value>,
    ) -> AnthropicRequest {
        AnthropicRequest {
            model: "claude-sonnet-4-6".to_string(),
            messages,
            system: None,
            max_tokens: Some(64),
            temperature: None,
            stream: None,
            tools: None,
            thinking,
            output_config,
            extra: serde_json::Map::new(),
        }
    }

    fn msg(role: &str, content: Value) -> crate::router::types::Message {
        crate::router::types::Message {
            role: role.to_string(),
            content,
            tool_call_id: None,
        }
    }

    #[test]
    fn context_gate_keeps_short_prompt_and_skips_long_prompt() {
        let config = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "maxPromptTokens": 10_000
            }
        })));
        let tiers = config.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();

        let (short_order, short_pin) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(10_000),
        );
        assert_eq!(short_pin, 0);
        assert_eq!(
            short_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "zai,glm-5.4",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        let (long_order, _) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(10_001),
        );
        assert_eq!(
            long_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );
    }

    #[test]
    fn quota_reserve_floor_gates_interval_and_weekly() {
        let config = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 50.0,
                "minWeeklyRemainingPct": 20.0
            }
        })));
        let tiers = config.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();

        // Healthy headroom on both interval and weekly -> kept.
        quota.update("minimax_plan", QuotaSnapshot::new(Some(50.0), Some(20.0)));
        let (ok_order, _) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
        );
        assert_eq!(ok_order.len(), 3);

        // Interval below floor -> gated out.
        quota.update("minimax_plan", QuotaSnapshot::new(Some(49.9), Some(80.0)));
        let (low_interval, _) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
        );
        assert_eq!(
            low_interval
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );

        // Weekly below floor -> gated out.
        quota.update("minimax_plan", QuotaSnapshot::new(Some(90.0), Some(19.9)));
        let (low_weekly, _) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
        );
        assert_eq!(
            low_weekly
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );
    }

    #[test]
    fn missing_or_stale_quota_snapshot_fails_open() {
        let config = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 50.0
            }
        })));
        let tiers = config.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();

        // Missing snapshot -> fail open.
        let (missing_order, _) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
        );
        assert_eq!(missing_order.len(), 3);

        // Stale snapshot -> fail open even if remaining pct was below floor.
        quota.update(
            "minimax_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(10.0),
                weekly_remaining_pct: Some(10.0),
                interval_remains_ms: None,
                weekly_remains_ms: None,
                captured_at: Instant::now() - Duration::from_secs(120),
            },
        );
        let (stale_order, _) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
        );
        assert_eq!(stale_order.len(), 3);
    }

    #[test]
    fn direct_and_strict_bypass_controls_work() {
        let quota = QuotaTracker::new();
        quota.update("minimax_plan", QuotaSnapshot::new(Some(10.0), Some(10.0)));
        let ewma = EwmaTracker::new();

        // Default bypass_on_direct = true, bypass_on_strict = true.
        let config = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "maxPromptTokens": 100,
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 50.0
            }
        })));
        let tiers = config.backend_tiers();

        let direct_model = ResolvedModel {
            client_model: "minimax,MiniMax-M4".to_string(),
            requested_model: "minimax,MiniMax-M4".to_string(),
            strict: None,
        };
        let (direct_order, direct_pin) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &direct_model,
            workload_tokens(50_000),
        );
        assert_eq!(direct_pin, 1);
        assert_eq!(direct_order[0].0, "minimax,MiniMax-M4");

        let strict_model = ResolvedModel {
            client_model: "strict:minimax,MiniMax-M4".to_string(),
            requested_model: "minimax,MiniMax-M4".to_string(),
            strict: Some(StrictRoute {
                route: "minimax,MiniMax-M4".to_string(),
                tier_name: "minimax".to_string(),
            }),
        };
        let (strict_order, strict_pin) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &strict_model,
            workload_tokens(50_000),
        );
        assert_eq!(strict_pin, 1);
        assert_eq!(
            strict_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["minimax,MiniMax-M4"]
        );

        // Explicitly disable bypassOnDirect while keeping fallback tiers.
        let no_direct_bypass = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 50.0,
                "bypassOnDirect": false
            }
        })));
        let (filtered_direct, filtered_pin) = candidate_order(
            &no_direct_bypass,
            &ewma,
            &quota,
            &tiers,
            &direct_model,
            workload_tokens(100),
        );
        assert_eq!(filtered_pin, 0);
        assert_eq!(
            filtered_direct
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );
    }

    #[test]
    fn promote_to_front_moves_surviving_tier_only_when_unpinned() {
        let config = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "maxPromptTokens": 1000,
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 50.0,
                "promoteToFront": true
            }
        })));
        let tiers = config.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();
        quota.update("minimax_plan", QuotaSnapshot::new(Some(80.0), Some(80.0)));

        // Unpinned and surviving -> promoted to front, preserving relative order of rest.
        let (promoted_order, promoted_pin) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(500),
        );
        assert_eq!(promoted_pin, 0);
        assert_eq!(
            promoted_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "minimax,MiniMax-M4",
                "zai,glm-5.4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        // Direct pin on zai,glm-5.4 -> pinned_prefix_len == 1, so promote_to_front does NOT preempt pin.
        let direct_zai = ResolvedModel {
            client_model: "zai,glm-5.4".to_string(),
            requested_model: "zai,glm-5.4".to_string(),
            strict: None,
        };
        let (pinned_order, pinned_len) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &direct_zai,
            workload_tokens(500),
        );
        assert_eq!(pinned_len, 1);
        assert_eq!(pinned_order[0].0, "zai,glm-5.4");

        // Friendly alias (e.g. `glm-5.4` -> `zai,glm-5.4` default) allows promote_to_front.
        let alias_default = ResolvedModel {
            client_model: "glm-5.4".to_string(),
            requested_model: "zai,glm-5.4".to_string(),
            strict: None,
        };
        let (aliased_order, aliased_pin) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &alias_default,
            workload_tokens(500),
        );
        assert_eq!(aliased_pin, 1);
        assert_eq!(aliased_order[0].0, "minimax,MiniMax-M4");
    }

    #[test]
    fn strata_context_gate_skips_the_tier_for_an_oversized_prompt() {
        // The Strata Qwen4-35B route advertises the model's native
        // 1,048,576-token context and rejects an oversized prompt instead of
        // truncating it. The policy gate keys on the route string, so the
        // router must consult the gate for
        // "strata-b550,qwen4-35b-a3b-strata" exactly as it does for any other
        // tier.
        let config = load_test_config(json!({
            "default": "strata-b550,qwen4-35b-a3b-strata",
            "strictTierOrder": true,
            "tiers": [
                "strata-b550,qwen4-35b-a3b-strata",
                "zai,glm-5.4"
            ],
            "tierGates": {
                "strata-b550,qwen4-35b-a3b-strata": {
                    "maxPromptTokens": 1044480,
                    "bypassOnDirect": false,
                    "bypassOnStrict": false
                }
            }
        }));
        let tiers = config.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();

        // A prompt that fits the advertised window keeps the Strata tier.
        let (fits, _) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(1_044_480),
        );
        assert_eq!(
            fits.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(),
            vec!["strata-b550,qwen4-35b-a3b-strata", "zai,glm-5.4"]
        );

        // One token over the ceiling drops the tier before dispatch.
        let (oversized, _) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(1_044_481),
        );
        assert_eq!(
            oversized
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4"]
        );

        // An explicit pin does not bypass the gate: the oversized prompt moves
        // to the larger-context tier instead of the capped server.
        let pinned = ResolvedModel {
            client_model: "strata-b550,qwen4-35b-a3b-strata".to_string(),
            requested_model: "strata-b550,qwen4-35b-a3b-strata".to_string(),
            strict: None,
        };
        let (pinned_order, pinned_len) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &pinned,
            workload_tokens(1_044_481),
        );
        assert_eq!(pinned_len, 0);
        assert_eq!(
            pinned_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4"]
        );
    }

    #[test]
    fn gating_never_leaves_non_empty_chain_empty() {
        let config = load_test_config(json!({
            "default": "minimax,MiniMax-M4",
            "strictTierOrder": true,
            "tiers": ["minimax,MiniMax-M4"],
            "tierGates": {
                "minimax,MiniMax-M4": {
                    "maxPromptTokens": 100,
                    "bypassOnStrict": false
                }
            }
        }));
        let tiers = config.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();

        let (order, _) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(50_000),
        );
        assert_eq!(
            order.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(),
            vec!["minimax,MiniMax-M4"]
        );

        // Even strict with bypassOnStrict=false fails open rather than returning empty.
        let strict_model = ResolvedModel {
            client_model: "strict:minimax,MiniMax-M4".to_string(),
            requested_model: "minimax,MiniMax-M4".to_string(),
            strict: Some(StrictRoute {
                route: "minimax,MiniMax-M4".to_string(),
                tier_name: "minimax".to_string(),
            }),
        };
        let (strict_order, strict_pin) = candidate_order(
            &config,
            &ewma,
            &quota,
            &tiers,
            &strict_model,
            workload_tokens(50_000),
        );
        assert_eq!(strict_pin, 1);
        assert_eq!(
            strict_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["minimax,MiniMax-M4"]
        );
    }

    #[test]
    fn rollover_taper_relaxes_interval_floor_near_reset() {
        let config = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 50.0,
                "intervalResetTaperWindowMs": 5_400_000, // 90m
                "minIntervalRemainingPctAtReset": 10.0
            }
        })));
        let tiers = config.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();

        // 3h before rollover (outside 90m window): 35% < 50% -> gated out.
        quota.update(
            "minimax_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(35.0),
                weekly_remaining_pct: Some(80.0),
                interval_remains_ms: Some(10_800_000),
                weekly_remains_ms: None,
                captured_at: Instant::now(),
            },
        );
        let (far_order, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            far_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );

        // 20m before rollover (inside 90m window): floor tapers to 10 + 40*(20/90) ≈ 18.89% -> 35% allowed.
        quota.update(
            "minimax_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(35.0),
                weekly_remaining_pct: Some(80.0),
                interval_remains_ms: Some(1_200_000),
                weekly_remains_ms: None,
                captured_at: Instant::now(),
            },
        );
        let (near_order, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            near_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "zai,glm-5.4",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        // Even at 5m before rollover (floor ≈ 12.22%), 11% is still below tapered floor -> gated out.
        quota.update(
            "minimax_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(11.0),
                weekly_remaining_pct: Some(80.0),
                interval_remains_ms: Some(300_000),
                weekly_remains_ms: None,
                captured_at: Instant::now(),
            },
        );
        let (below_reset_order, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            below_reset_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );
    }

    #[test]
    fn split_promote_vs_fallback_floor_partitions_correctly() {
        let config = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 20.0,
                "promoteMinIntervalRemainingPct": 60.0,
                "promoteMinWeeklyRemainingPct": 30.0,
                "promoteToFront": true
            }
        })));
        let tiers = config.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();

        // Missing snapshot -> fails closed for promotion (Z.AI stays first), fails open for fallback.
        let (missing_order, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            missing_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "zai,glm-5.4",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        // 65% interval + 50% weekly -> M4 promotes ahead of Z.AI.
        quota.update("minimax_plan", QuotaSnapshot::new(Some(65.0), Some(50.0)));
        let (high_order, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            high_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "minimax,MiniMax-M4",
                "zai,glm-5.4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        // 35% interval + 50% weekly -> does NOT promote ahead of Z.AI, stays eligible as fallback.
        quota.update("minimax_plan", QuotaSnapshot::new(Some(35.0), Some(50.0)));
        let (mid_order, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            mid_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "zai,glm-5.4",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        // 65% interval + 20% weekly -> weekly below promoteMinWeeklyRemainingPct, stays behind Z.AI.
        quota.update("minimax_plan", QuotaSnapshot::new(Some(65.0), Some(20.0)));
        let (low_weekly_promote, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            low_weekly_promote
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "zai,glm-5.4",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        // 10% interval -> gated out completely.
        quota.update("minimax_plan", QuotaSnapshot::new(Some(10.0), Some(50.0)));
        let (low_order, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            low_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );
    }

    #[test]
    fn headroom_scaled_max_prompt_tokens_expands_only_with_healthy_interval_and_weekly() {
        let config = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "maxPromptTokens": 100_000,
                "maxPromptTokensAtFullQuota": 160_000,
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 50.0
            }
        })));
        let tiers = config.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();

        // At 55% interval (scale = 100k + 60k*(5/50) = 106k) -> 140k prompt rejected.
        quota.update("minimax_plan", QuotaSnapshot::new(Some(55.0), Some(80.0)));
        let (mid_int, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(140_000),
            12,
        );
        assert_eq!(
            mid_int.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );

        // At 95% interval but 40% weekly (< 50%) -> stays at base 100k -> 140k rejected.
        quota.update("minimax_plan", QuotaSnapshot::new(Some(95.0), Some(40.0)));
        let (low_wk, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(140_000),
            12,
        );
        assert_eq!(
            low_wk.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );

        // At 95% interval but missing weekly (None) -> fail closed to base 100k -> 140k rejected.
        quota.update("minimax_plan", QuotaSnapshot::new(Some(95.0), None));
        let (none_wk, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(140_000),
            12,
        );
        assert_eq!(
            none_wk.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );

        // At 95% interval (scale = 100k + 60k*(45/50) = 154k) and 80% weekly -> 140k admitted!
        quota.update("minimax_plan", QuotaSnapshot::new(Some(95.0), Some(80.0)));
        let (high_both, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(140_000),
            12,
        );
        assert_eq!(
            high_both
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "zai,glm-5.4",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        // Configured minWeeklyRemainingPct (25%) replaces the default 50% expansion guard.
        let wk_cfg = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "maxPromptTokens": 100_000,
                "maxPromptTokensAtFullQuota": 160_000,
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 50.0,
                "minWeeklyRemainingPct": 25.0
            }
        })));
        quota.update("minimax_plan", QuotaSnapshot::new(Some(95.0), Some(30.0)));
        let (above_cfg_wk, _) = candidate_order_at_utc_hour(
            &wk_cfg,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(140_000),
            12,
        );
        assert_eq!(
            above_cfg_wk
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "zai,glm-5.4",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        quota.update("minimax_plan", QuotaSnapshot::new(Some(95.0), Some(20.0)));
        let (below_cfg_wk, _) = candidate_order_at_utc_hour(
            &wk_cfg,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(140_000),
            12,
        );
        assert_eq!(
            below_cfg_wk
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );
    }

    #[test]
    fn utc_window_overrides_wrap_midnight_and_enforce_bypass_on_direct() {
        let config = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 35.0,
                "bypassOnDirect": false,
                "windowOverrides": [
                    {
                        "startHourUtc": 15,
                        "endHourUtc": 1,
                        "minIntervalRemainingPct": 10.0
                    }
                ]
            }
        })));
        let tiers = config.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();
        quota.update("minimax_plan", QuotaSnapshot::new(Some(25.0), Some(80.0)));

        let direct_m4 = ResolvedModel {
            client_model: "minimax,MiniMax-M4".to_string(),
            requested_model: "minimax,MiniMax-M4".to_string(),
            strict: None,
        };

        // Peak UTC hours [1..15) -> base minInterval 35%, bypassOnDirect=false -> 25% gated out!
        for peak_hour in [1_u8, 8, 14] {
            let (order, pin) = candidate_order_at_utc_hour(
                &config,
                &ewma,
                &quota,
                &tiers,
                &direct_m4,
                workload_tokens(100),
                peak_hour,
            );
            assert_eq!(pin, 0, "peak hour {peak_hour} must drop direct pin");
            assert_eq!(
                order.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(),
                vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
            );
        }

        // Off-peak UTC hours [15..24) and [0..1) -> override minInterval 10% -> 25% allowed!
        for offpeak_hour in [15_u8, 20, 23, 0] {
            let (order, pin) = candidate_order_at_utc_hour(
                &config,
                &ewma,
                &quota,
                &tiers,
                &direct_m4,
                workload_tokens(100),
                offpeak_hour,
            );
            assert_eq!(pin, 1, "off-peak hour {offpeak_hour} must keep direct pin");
            assert_eq!(order[0].0, "minimax,MiniMax-M4");
        }
    }

    #[test]
    fn request_workload_extraction_classifies_continuations_thinking_and_images() {
        // Fresh human user text
        let fresh = make_request(vec![msg("user", json!("Summarize this file"))], None, None);
        assert_eq!(
            RequestWorkload::from_request(&fresh, 420),
            RequestWorkload {
                prompt_tokens: 420,
                message_count: 1,
                is_tool_result_continuation: false,
                has_thinking: false,
                has_images: false,
            }
        );

        // Pure tool_result continuation (Anthropic blocks, whitespace-only text allowed)
        let pure_tool_result = make_request(
            vec![
                msg("user", json!("run ls")),
                msg(
                    "assistant",
                    json!([{"type": "tool_use", "id": "1", "name": "ls", "input": {}}]),
                ),
                msg(
                    "user",
                    json!([
                        {"type": "tool_result", "tool_use_id": "1", "content": "ok"},
                        {"type": "text", "text": "   \n "}
                    ]),
                ),
            ],
            None,
            None,
        );
        let wl = RequestWorkload::from_request(&pure_tool_result, 800);
        assert!(wl.is_tool_result_continuation);
        assert_eq!(wl.message_count, 3);

        // Role == "tool" continuation
        let role_tool = make_request(vec![msg("tool", json!("output"))], None, None);
        assert!(RequestWorkload::from_request(&role_tool, 100).is_tool_result_continuation);

        // Mixed tool_result + non-whitespace user text -> NOT pure continuation
        let mixed = make_request(
            vec![msg(
                "user",
                json!([
                    {"type": "tool_result", "tool_use_id": "1", "content": "ok"},
                    {"type": "text", "text": "Now explain why it failed"}
                ]),
            )],
            None,
            None,
        );
        assert!(!RequestWorkload::from_request(&mixed, 100).is_tool_result_continuation);

        // Thinking enabled vs disabled & output_config.effort
        let thinking_on = make_request(
            vec![msg("user", json!("hi"))],
            Some(json!({"type": "enabled", "budget_tokens": 1024})),
            None,
        );
        assert!(RequestWorkload::from_request(&thinking_on, 10).has_thinking);

        for disabled_thinking in [json!({"type": "disabled"}), json!(false), Value::Null] {
            let req = make_request(
                vec![msg("user", json!("hi"))],
                Some(disabled_thinking),
                None,
            );
            assert!(!RequestWorkload::from_request(&req, 10).has_thinking);
        }

        let effort_high = make_request(
            vec![msg("user", json!("hi"))],
            Some(json!({"type": "disabled"})),
            Some(json!({"effort": "high"})),
        );
        assert!(RequestWorkload::from_request(&effort_high, 10).has_thinking);

        for off_effort in ["", "   ", "none", "off", "disabled", "NONE"] {
            let req = make_request(
                vec![msg("user", json!("hi"))],
                None,
                Some(json!({"effort": off_effort})),
            );
            assert!(!RequestWorkload::from_request(&req, 10).has_thinking);
        }

        // Top-level image / image_url and nested tool_result image
        let top_image = make_request(
            vec![
                msg(
                    "user",
                    json!([{"type": "image", "source": {"type": "base64"}}]),
                ),
                msg("assistant", json!("seen")),
                msg("user", json!("follow-up")),
            ],
            None,
            None,
        );
        assert!(RequestWorkload::from_request(&top_image, 100).has_images);

        let top_image_url = make_request(
            vec![msg(
                "user",
                json!([{"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}]),
            )],
            None,
            None,
        );
        assert!(RequestWorkload::from_request(&top_image_url, 100).has_images);

        let nested_tool_image = make_request(
            vec![msg(
                "user",
                json!([{
                    "type": "tool_result",
                    "tool_use_id": "1",
                    "content": [{"type": "image", "source": {"type": "base64"}}]
                }]),
            )],
            None,
            None,
        );
        let nested_wl = RequestWorkload::from_request(&nested_tool_image, 100);
        assert!(nested_wl.has_images);
        assert!(nested_wl.is_tool_result_continuation);

        // "human" role tool_result continuation is accepted.
        let human_tool_result = make_request(
            vec![msg(
                "human",
                json!([{"type": "tool_result", "tool_use_id": "1", "content": "ok"}]),
            )],
            None,
            None,
        );
        assert!(RequestWorkload::from_request(&human_tool_result, 100).is_tool_result_continuation);

        // [tool_result, image] and [tool_result, document] carry new user content -> NOT pure continuation.
        for extra_block in [
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}}),
            json!({"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "AA=="}}),
        ] {
            let req = make_request(
                vec![msg(
                    "user",
                    json!([
                        {"type": "tool_result", "tool_use_id": "1", "content": "ok"},
                        extra_block
                    ]),
                )],
                None,
                None,
            );
            assert!(!RequestWorkload::from_request(&req, 100).is_tool_result_continuation);
        }

        // Strict thinking allowlist + extra.reasoning_effort / extra.reasoning.effort
        for non_thinking in [json!({}), json!({"type": "DISABLED"}), json!("disabled")] {
            let req = make_request(vec![msg("user", json!("hi"))], Some(non_thinking), None);
            assert!(!RequestWorkload::from_request(&req, 10).has_thinking);
        }
        for active_thinking in [json!(true), json!({"type": "ADAPTIVE"})] {
            let req = make_request(vec![msg("user", json!("hi"))], Some(active_thinking), None);
            assert!(RequestWorkload::from_request(&req, 10).has_thinking);
        }

        let mut extra_effort_req = make_request(vec![msg("user", json!("hi"))], None, None);
        extra_effort_req
            .extra
            .insert("reasoning_effort".to_string(), json!("high"));
        assert!(RequestWorkload::from_request(&extra_effort_req, 10).has_thinking);

        let mut extra_nested_effort_req = make_request(vec![msg("user", json!("hi"))], None, None);
        extra_nested_effort_req
            .extra
            .insert("reasoning".to_string(), json!({"effort": "medium"}));
        assert!(RequestWorkload::from_request(&extra_nested_effort_req, 10).has_thinking);

        let mut extra_off_req = make_request(vec![msg("user", json!("hi"))], None, None);
        extra_off_req
            .extra
            .insert("reasoning".to_string(), json!({"effort": "none"}));
        assert!(!RequestWorkload::from_request(&extra_off_req, 10).has_thinking);

        // Image block inside request.system array
        let mut system_image_req = make_request(vec![msg("user", json!("hi"))], None, None);
        system_image_req.system = Some(json!([
            {"type": "text", "text": "system context"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}}
        ]));
        assert!(RequestWorkload::from_request(&system_image_req, 10).has_images);
    }

    #[test]
    fn workload_gates_filter_by_tokens_messages_continuations_thinking_and_images() {
        let config = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "minPromptTokens": 200,
                "maxMessageCount": 4,
                "excludeToolContinuations": true,
                "requireThinking": true,
                "excludeImages": true
            }
        })));
        let tiers = config.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();

        let eligible = RequestWorkload {
            prompt_tokens: 200,
            message_count: 4,
            is_tool_result_continuation: false,
            has_thinking: true,
            has_images: false,
        };
        let (ok, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            eligible,
            12,
        );
        assert_eq!(
            ok.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(),
            vec![
                "zai,glm-5.4",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        let blocked_cases = [
            RequestWorkload {
                prompt_tokens: 199,
                ..eligible
            },
            RequestWorkload {
                message_count: 5,
                ..eligible
            },
            RequestWorkload {
                is_tool_result_continuation: true,
                ..eligible
            },
            RequestWorkload {
                has_thinking: false,
                ..eligible
            },
            RequestWorkload {
                has_images: true,
                ..eligible
            },
        ];
        for blocked in blocked_cases {
            let (order, _) = candidate_order_at_utc_hour(
                &config,
                &ewma,
                &quota,
                &tiers,
                &unpinned_model(),
                blocked,
                12,
            );
            assert_eq!(
                order.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(),
                vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"],
                "expected MiniMax-M4 to be gated out for {blocked:?}"
            );
        }
    }

    #[test]
    fn workload_gates_respect_bypass_on_direct_and_strict() {
        let tiers = vec![
            "zai,glm-5.4".to_string(),
            "minimax,MiniMax-M4".to_string(),
            "minimax,MiniMax-M3.1-Flash".to_string(),
        ];
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();
        let direct_m4 = ResolvedModel {
            client_model: "minimax,MiniMax-M4".to_string(),
            requested_model: "minimax,MiniMax-M4".to_string(),
            strict: None,
        };
        let strict_m4 = ResolvedModel {
            client_model: "strict:minimax,MiniMax-M4".to_string(),
            requested_model: "minimax,MiniMax-M4".to_string(),
            strict: Some(StrictRoute {
                route: "minimax,MiniMax-M4".to_string(),
                tier_name: "minimax".to_string(),
            }),
        };
        let continuation = RequestWorkload {
            prompt_tokens: 100,
            message_count: 3,
            is_tool_result_continuation: true,
            has_thinking: false,
            has_images: false,
        };

        // bypassOnDirect: true (and bypassOnStrict: true) bypasses excludeToolContinuations.
        let cfg_bypass = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "excludeToolContinuations": true,
                "bypassOnDirect": true,
                "bypassOnStrict": true
            }
        })));
        let (direct_ok, direct_pin) = candidate_order_at_utc_hour(
            &cfg_bypass,
            &ewma,
            &quota,
            &tiers,
            &direct_m4,
            continuation,
            12,
        );
        assert_eq!(direct_pin, 1);
        assert_eq!(direct_ok[0].0, "minimax,MiniMax-M4");

        let (strict_ok, strict_pin) = candidate_order_at_utc_hour(
            &cfg_bypass,
            &ewma,
            &quota,
            &tiers,
            &strict_m4,
            continuation,
            12,
        );
        assert_eq!(strict_pin, 1);
        assert_eq!(
            strict_ok
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["minimax,MiniMax-M4"]
        );

        // bypassOnDirect: false enforces excludeToolContinuations on direct pin.
        let cfg_enforce = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "excludeToolContinuations": true,
                "bypassOnDirect": false
            }
        })));
        let (direct_filtered, filtered_pin) = candidate_order_at_utc_hour(
            &cfg_enforce,
            &ewma,
            &quota,
            &tiers,
            &direct_m4,
            continuation,
            12,
        );
        assert_eq!(filtered_pin, 0);
        assert_eq!(
            direct_filtered
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );
    }

    #[test]
    fn workload_gates_switch_with_active_vs_inactive_utc_window_override() {
        let cfg = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "minPromptTokens": 1_000,
                "excludeToolContinuations": true,
                "promoteToFront": true,
                "windowOverrides": [{
                    "startHourUtc": 15,
                    "endHourUtc": 1,
                    "minPromptTokens": 100,
                    "excludeToolContinuations": false
                }]
            }
        })));
        let tiers = cfg.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();
        let continuation_small = RequestWorkload {
            prompt_tokens: 200,
            message_count: 3,
            is_tool_result_continuation: true,
            has_thinking: false,
            has_images: false,
        };

        // Peak hour (window inactive): minPromptTokens=1000 & excludeToolContinuations=true -> gated out.
        let (peak_order, _) = candidate_order_at_utc_hour(
            &cfg,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            continuation_small,
            10,
        );
        assert_eq!(
            peak_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );

        // Off-peak hour (window active): minPromptTokens=100 & excludeToolContinuations=false -> admitted & promoted.
        let (offpeak_order, _) = candidate_order_at_utc_hour(
            &cfg,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            continuation_small,
            20,
        );
        assert_eq!(
            offpeak_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "minimax,MiniMax-M4",
                "zai,glm-5.4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );
    }

    #[test]
    fn fallback_and_promotion_taper_to_same_reset_endpoint() {
        // Without minIntervalRemainingPctAtReset, both fallback (40%) and promotion (60%)
        // taper toward 0.0 inside the 90m window.
        let unset_reset_cfg = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 40.0,
                "promoteMinIntervalRemainingPct": 60.0,
                "intervalResetTaperWindowMs": 5_400_000,
                "promoteToFront": true
            }
        })));
        let tiers = unset_reset_cfg.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();

        // 5m before reset (frac = 1/18): fallback floor = 2.22%, promote floor = 3.33%.
        // At 10% remaining (well below fallback floor 40%), promotion still succeeds because
        // promotion tapers toward 0.0 rather than 40.0.
        quota.update(
            "minimax_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(10.0),
                weekly_remaining_pct: Some(80.0),
                interval_remains_ms: Some(300_000),
                weekly_remains_ms: None,
                captured_at: Instant::now(),
            },
        );
        let (promo_order, _) = candidate_order_at_utc_hour(
            &unset_reset_cfg,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            promo_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "minimax,MiniMax-M4",
                "zai,glm-5.4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        // At 2.5% remaining (between 2.22% and 3.33%): fallback allowed, promotion denied.
        quota.update(
            "minimax_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(2.5),
                weekly_remaining_pct: Some(80.0),
                interval_remains_ms: Some(300_000),
                weekly_remains_ms: None,
                captured_at: Instant::now(),
            },
        );
        let (fallback_only, _) = candidate_order_at_utc_hour(
            &unset_reset_cfg,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            fallback_only
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "zai,glm-5.4",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        // With explicit minIntervalRemainingPctAtReset=10.0: at 5m (frac = 1/18),
        // fallback floor = 11.67%, promote floor = 12.78%. At 10.5%, both are gated out.
        let explicit_reset_cfg = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 40.0,
                "promoteMinIntervalRemainingPct": 60.0,
                "intervalResetTaperWindowMs": 5_400_000,
                "minIntervalRemainingPctAtReset": 10.0,
                "promoteToFront": true
            }
        })));
        quota.update(
            "minimax_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(10.5),
                weekly_remaining_pct: Some(80.0),
                interval_remains_ms: Some(300_000),
                weekly_remains_ms: None,
                captured_at: Instant::now(),
            },
        );
        let (gated_order, _) = candidate_order_at_utc_hour(
            &explicit_reset_cfg,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            gated_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );
    }

    #[test]
    fn window_overrides_toggle_bypass_on_direct_between_peak_and_offpeak() {
        // Peak base enforces bypassOnDirect=false; off-peak window [15..1) restores bypassOnDirect=true
        // even when remaining quota (5%) is below the base floor (35%).
        let config = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 35.0,
                "bypassOnDirect": false,
                "windowOverrides": [
                    {
                        "startHourUtc": 15,
                        "endHourUtc": 1,
                        "bypassOnDirect": true
                    }
                ]
            }
        })));
        let tiers = config.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();
        quota.update("minimax_plan", QuotaSnapshot::new(Some(5.0), Some(80.0)));

        let direct_m4 = ResolvedModel {
            client_model: "minimax,MiniMax-M4".to_string(),
            requested_model: "minimax,MiniMax-M4".to_string(),
            strict: None,
        };

        // Peak hour (10 UTC): bypassOnDirect=false -> 5% < 35% -> direct pin gated out.
        let (peak_order, peak_pin) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &direct_m4,
            workload_tokens(100),
            10,
        );
        assert_eq!(peak_pin, 0);
        assert_eq!(
            peak_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );

        // Off-peak hour (20 UTC): override bypassOnDirect=true -> direct pin bypasses 35% floor.
        let (offpeak_order, offpeak_pin) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &direct_m4,
            workload_tokens(100),
            20,
        );
        assert_eq!(offpeak_pin, 1);
        assert_eq!(offpeak_order[0].0, "minimax,MiniMax-M4");
    }

    #[test]
    fn single_snapshot_evaluates_fallback_and_promotion_consistently() {
        let config = load_test_config(base_router(json!({
            "minimax,MiniMax-M4": {
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 20.0,
                "minWeeklyRemainingPct": 30.0,
                "promoteMinIntervalRemainingPct": 60.0,
                "promoteToFront": true
            }
        })));
        let gate = config
            .router()
            .tier_gates
            .get("minimax,MiniMax-M4")
            .expect("configured gate");
        let eff = effective_gate(gate, 12, None);

        // Snapshot (35%, 80%): above fallback floors (20%, 30%) but below promote floor (60%).
        let fallback_snap = QuotaSnapshot::new(Some(35.0), Some(80.0));
        assert!(gate_allows_candidate(
            "minimax,MiniMax-M4",
            &eff,
            workload_tokens(100),
            Some(&fallback_snap)
        ));
        assert!(!gate_allows_promotion(&eff, Some(&fallback_snap)));
        assert_eq!(
            evaluate_tier_gate_snapshot(
                "minimax,MiniMax-M4",
                &eff,
                workload_tokens(100),
                false,
                Some(&fallback_snap)
            ),
            (true, false)
        );

        // Snapshot (65%, 10%): above promote interval floor (60%) but below fallback weekly
        // floor (30%). Evaluating both against the single snapshot must reject fallback and
        // never promote.
        let weekly_blocked_snap = QuotaSnapshot::new(Some(65.0), Some(10.0));
        assert!(!gate_allows_candidate(
            "minimax,MiniMax-M4",
            &eff,
            workload_tokens(100),
            Some(&weekly_blocked_snap)
        ));
        assert_eq!(
            evaluate_tier_gate_snapshot(
                "minimax,MiniMax-M4",
                &eff,
                workload_tokens(100),
                false,
                Some(&weekly_blocked_snap)
            ),
            (false, false)
        );

        // Snapshot (65%, 80%): satisfies both fallback and promotion.
        let promote_snap = QuotaSnapshot::new(Some(65.0), Some(80.0));
        assert_eq!(
            evaluate_tier_gate_snapshot(
                "minimax,MiniMax-M4",
                &eff,
                workload_tokens(100),
                false,
                Some(&promote_snap)
            ),
            (true, true)
        );

        // End-to-end check through candidate_order_at_utc_hour.
        let tiers = config.backend_tiers();
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();

        quota.update("minimax_plan", fallback_snap);
        let (fallback_order, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            fallback_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "zai,glm-5.4",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        quota.update("minimax_plan", weekly_blocked_snap);
        let (rejected_order, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            rejected_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );

        quota.update("minimax_plan", promote_snap);
        let (promoted_order, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            promoted_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "minimax,MiniMax-M4",
                "zai,glm-5.4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );
    }

    #[test]
    fn promote_min_urgency_keeps_primary_first_when_urgent_and_yields_when_comfortable() {
        let mut router = base_router(json!({
            "zai,glm-5.4": {
                "quotaSource": "zai_plan",
                "promoteToFront": true,
                "promoteMinUrgencyPctPerHour": 25.0
            },
            "minimax,MiniMax-M4": {
                "quotaSource": "minimax_plan",
                "promoteToFront": true,
                "promoteMinIntervalRemainingPct": 35.0,
                "promoteMinWeeklyRemainingPct": 20.0
            }
        }));
        router["quotaSources"]["zai_plan"] = json!({
            "kind": "file_snapshot",
            "snapshotFile": "/tmp/zai.json"
        });
        let config = load_test_config(router);
        let ewma = EwmaTracker::new();
        let quota = QuotaTracker::new();
        let tiers = vec![
            "zai,glm-5.4".to_string(),
            "minimax,MiniMax-M4".to_string(),
            "minimax,MiniMax-M3.1-Flash".to_string(),
        ];

        // Healthy MiniMax eligible for promotion.
        quota.update(
            "minimax_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(80.0),
                weekly_remaining_pct: Some(50.0),
                interval_remains_ms: Some(3_600_000),
                weekly_remains_ms: None,
                captured_at: Instant::now(),
            },
        );

        // Case 1: Z.AI has 90% left with 2h remaining -> 45%/hr >= 25%/hr -> Z.AI stays first.
        quota.update(
            "zai_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(90.0),
                weekly_remaining_pct: None,
                interval_remains_ms: Some(7_200_000),
                weekly_remains_ms: None,
                captured_at: Instant::now(),
            },
        );
        let (urgent_order, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            urgent_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "zai,glm-5.4",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        // Case 2: Z.AI has 80% left with 4.5h remaining -> 17.8%/hr < 25%/hr -> MiniMax promotes ahead.
        quota.update(
            "zai_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(80.0),
                weekly_remaining_pct: None,
                interval_remains_ms: Some(16_200_000),
                weekly_remains_ms: None,
                captured_at: Instant::now(),
            },
        );
        let (comfortable_order, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            comfortable_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "minimax,MiniMax-M4",
                "zai,glm-5.4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );

        // Case 3: Z.AI remains_ms == 0 fails closed -> MiniMax promotes ahead.
        quota.update(
            "zai_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(90.0),
                weekly_remaining_pct: None,
                interval_remains_ms: Some(0),
                weekly_remains_ms: None,
                captured_at: Instant::now(),
            },
        );
        let (zero_ms_order, _) = candidate_order_at_utc_hour(
            &config,
            &ewma,
            &quota,
            &tiers,
            &unpinned_model(),
            workload_tokens(100),
            12,
        );
        assert_eq!(
            zero_ms_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec![
                "minimax,MiniMax-M4",
                "zai,glm-5.4",
                "minimax,MiniMax-M3.1-Flash"
            ]
        );
    }
}
