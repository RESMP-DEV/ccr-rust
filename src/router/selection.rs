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

use tracing::{debug, info, warn};

use crate::config::{Config, TierGateConfig};
use crate::quota::QuotaTracker;
use crate::routing::EwmaTracker;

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

fn gate_allows_candidate(
    config: &Config,
    quota_tracker: &QuotaTracker,
    tier: &str,
    gate: &TierGateConfig,
    prompt_tokens: u64,
) -> bool {
    if let Some(max_tokens) = gate.max_prompt_tokens {
        if prompt_tokens > max_tokens {
            info!(
                tier = %tier,
                prompt_tokens,
                max_prompt_tokens = max_tokens,
                "Tier gated out by maxPromptTokens"
            );
            return false;
        }
    }

    if let Some(src_name) = gate.quota_source.as_deref() {
        let Some(src_cfg) = config.router().quota_sources.get(src_name) else {
            // Unconfigured source fails open so routing never stalls.
            return true;
        };
        let stale_after = Duration::from_millis(src_cfg.stale_after_ms);
        let Some(snapshot) = quota_tracker.snapshot_if_fresh(src_name, stale_after) else {
            // Missing or expired snapshot fails open.
            return true;
        };
        if let Some(floor) = gate.min_interval_remaining_pct {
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
        if let Some(floor) = gate.min_weekly_remaining_pct {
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

/// Build the ordered candidate list and the pinned-prefix length.
pub(super) fn candidate_order(
    config: &Config,
    ewma_tracker: &EwmaTracker,
    quota_tracker: &QuotaTracker,
    tiers: &[String],
    resolved_model: &ResolvedModel,
    prompt_tokens: u64,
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
        let keep = match tier_gates.get(&tier) {
            None => true,
            Some(gate) => {
                let bypassed = (strict_model && gate.bypass_on_strict)
                    || (!strict_model && idx < pinned_prefix_len && gate.bypass_on_direct);
                bypassed || gate_allows_candidate(config, quota_tracker, &tier, gate, prompt_tokens)
            }
        };
        if keep {
            if idx < pinned_prefix_len {
                surviving_pinned_prefix_len += 1;
            }
            surviving.push((tier, tier_name));
        }
    }

    if surviving.is_empty() {
        warn!(
            prompt_tokens,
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
            .is_some_and(|(tier, _)| tier == &config.router().default);
    if !strict_model && (surviving_pinned_prefix_len == 0 || aliased_to_default) {
        let (promoted, rest): (Vec<_>, Vec<_>) = surviving.into_iter().partition(|(tier, _)| {
            tier_gates
                .get(tier)
                .is_some_and(|gate| gate.promote_to_front)
        });
        if !promoted.is_empty() && aliased_to_default {
            surviving_pinned_prefix_len = promoted.len();
        }
        surviving = promoted.into_iter().chain(rest).collect();
    }

    (surviving, surviving_pinned_prefix_len)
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

        let (short_order, short_pin) =
            candidate_order(&config, &ewma, &quota, &tiers, &unpinned_model(), 10_000);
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

        let (long_order, _) =
            candidate_order(&config, &ewma, &quota, &tiers, &unpinned_model(), 10_001);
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
        quota.update(
            "minimax_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(50.0),
                weekly_remaining_pct: Some(20.0),
                captured_at: Instant::now(),
            },
        );
        let (ok_order, _) = candidate_order(&config, &ewma, &quota, &tiers, &unpinned_model(), 100);
        assert_eq!(ok_order.len(), 3);

        // Interval below floor -> gated out.
        quota.update(
            "minimax_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(49.9),
                weekly_remaining_pct: Some(80.0),
                captured_at: Instant::now(),
            },
        );
        let (low_interval, _) =
            candidate_order(&config, &ewma, &quota, &tiers, &unpinned_model(), 100);
        assert_eq!(
            low_interval
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["zai,glm-5.4", "minimax,MiniMax-M3.1-Flash"]
        );

        // Weekly below floor -> gated out.
        quota.update(
            "minimax_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(90.0),
                weekly_remaining_pct: Some(19.9),
                captured_at: Instant::now(),
            },
        );
        let (low_weekly, _) =
            candidate_order(&config, &ewma, &quota, &tiers, &unpinned_model(), 100);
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
        let (missing_order, _) =
            candidate_order(&config, &ewma, &quota, &tiers, &unpinned_model(), 100);
        assert_eq!(missing_order.len(), 3);

        // Stale snapshot -> fail open even if remaining pct was below floor.
        quota.update(
            "minimax_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(10.0),
                weekly_remaining_pct: Some(10.0),
                captured_at: Instant::now() - Duration::from_secs(120),
            },
        );
        let (stale_order, _) =
            candidate_order(&config, &ewma, &quota, &tiers, &unpinned_model(), 100);
        assert_eq!(stale_order.len(), 3);
    }

    #[test]
    fn direct_and_strict_bypass_controls_work() {
        let quota = QuotaTracker::new();
        quota.update(
            "minimax_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(10.0),
                weekly_remaining_pct: Some(10.0),
                captured_at: Instant::now(),
            },
        );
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
        let (direct_order, direct_pin) =
            candidate_order(&config, &ewma, &quota, &tiers, &direct_model, 50_000);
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
        let (strict_order, strict_pin) =
            candidate_order(&config, &ewma, &quota, &tiers, &strict_model, 50_000);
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
        let (filtered_direct, filtered_pin) =
            candidate_order(&no_direct_bypass, &ewma, &quota, &tiers, &direct_model, 100);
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
        quota.update(
            "minimax_plan",
            QuotaSnapshot {
                interval_remaining_pct: Some(80.0),
                weekly_remaining_pct: Some(80.0),
                captured_at: Instant::now(),
            },
        );

        // Unpinned and surviving -> promoted to front, preserving relative order of rest.
        let (promoted_order, promoted_pin) =
            candidate_order(&config, &ewma, &quota, &tiers, &unpinned_model(), 500);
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
        let (pinned_order, pinned_len) =
            candidate_order(&config, &ewma, &quota, &tiers, &direct_zai, 500);
        assert_eq!(pinned_len, 1);
        assert_eq!(pinned_order[0].0, "zai,glm-5.4");

        // Friendly alias (e.g. `glm-5.4` -> `zai,glm-5.4` default) allows promote_to_front.
        let alias_default = ResolvedModel {
            client_model: "glm-5.4".to_string(),
            requested_model: "zai,glm-5.4".to_string(),
            strict: None,
        };
        let (aliased_order, aliased_pin) =
            candidate_order(&config, &ewma, &quota, &tiers, &alias_default, 500);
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
        let (fits, _) =
            candidate_order(&config, &ewma, &quota, &tiers, &unpinned_model(), 1_044_480);
        assert_eq!(
            fits.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(),
            vec!["strata-b550,qwen4-35b-a3b-strata", "zai,glm-5.4"]
        );

        // One token over the ceiling drops the tier before dispatch.
        let (oversized, _) =
            candidate_order(&config, &ewma, &quota, &tiers, &unpinned_model(), 1_044_481);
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
        let (pinned_order, pinned_len) =
            candidate_order(&config, &ewma, &quota, &tiers, &pinned, 1_044_481);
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

        let (order, _) = candidate_order(&config, &ewma, &quota, &tiers, &unpinned_model(), 50_000);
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
        let (strict_order, strict_pin) =
            candidate_order(&config, &ewma, &quota, &tiers, &strict_model, 50_000);
        assert_eq!(strict_pin, 1);
        assert_eq!(
            strict_order
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["minimax,MiniMax-M4"]
        );
    }
}
