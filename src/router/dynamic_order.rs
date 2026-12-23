// SPDX-License-Identifier: AGPL-3.0-or-later
//! Deterministic utilization- and peak/off-peak-aware tier scorer.
//!
//! Given a candidate tier, the scorer derives a continuous composite from:
//!
//! * `base_weight` — the operator's static relative preference;
//! * effective unit cost — `baseCost`, with the last matching UTC cost
//!   window's `baseCostOverride` replacing it and every matching `multiplier`
//!   scaling it, further discounted by `cacheReadDiscount` when the tier is
//!   the sticky KV-cache provider;
//! * quota headroom — fresh `interval_remaining_pct` and
//!   `weekly_remaining_pct`, damped by `weeklyScarcityPower`;
//! * urgency — a smooth boost once rolling burn-down exceeds the target while
//!   weekly headroom is healthy;
//! * burn-rate damping — a reciprocal penalty for runaway drains; and
//! * a bounded additive KV-cache stickiness bonus.
//!
//! Every factor is neutral (`1.0`) when telemetry is absent or stale, so the
//! scorer never fails closed. Ordering is deterministic: candidates sort by
//! `(eligible, composite_score, tier)` and the pinned prefix is never moved.

use chrono::{DateTime, Datelike, Timelike, Utc};
use serde::Serialize;

use crate::config::{Config, DynamicOrderConfig, DynamicScorerWeights};
use crate::quota::{QuotaSnapshot, QuotaTracker};

use super::selection::{fresh_snapshot, tapered_interval_floor};

/// Floor applied to effective unit cost before inversion so a zero or
/// near-zero cost cannot produce an unbounded score.
pub(super) const MIN_EFFECTIVE_UNIT_COST: f64 = 0.05;

/// Score breakdown for one tier at one instant.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct ScoredTier {
    pub tier: String,
    pub eligible: bool,
    pub gate_reason: Option<String>,
    pub base_weight: f64,
    pub window_cost_multiplier: f64,
    pub effective_unit_cost: f64,
    pub headroom_factor: f64,
    pub urgency_factor: f64,
    pub burn_rate_factor: f64,
    pub sticky_bonus: f64,
    pub composite_score: f64,
    pub effective_rank: Option<usize>,
}

/// Result of applying the dynamic scorer to one candidate list.
#[derive(Debug, Clone, PartialEq)]
pub struct DynamicOrderOutcome {
    pub ordered: Vec<(String, String)>,
    pub scored: Vec<ScoredTier>,
    /// True when the unpinned tail's tier order changed.
    pub reordered: bool,
    /// Largest KV-cache stickiness bonus applied in this decision.
    pub cache_bonus: f64,
}

fn finite_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        fallback
    }
}

/// Headroom multiplier: `1 + headroomWeight * interval * weekly^power`.
/// Only called with a fresh snapshot; callers use `1.0` otherwise.
pub(super) fn headroom_factor(
    interval_frac: Option<f64>,
    weekly_frac: Option<f64>,
    weights: &DynamicScorerWeights,
) -> f64 {
    let interval = finite_or(interval_frac.unwrap_or(1.0), 1.0).clamp(0.0, 1.0);
    let weekly = finite_or(weekly_frac.unwrap_or(1.0), 1.0).clamp(0.0, 1.0);
    let damped = weekly.powf(finite_or(weights.weekly_scarcity_power, 1.0).max(0.0));
    1.0 + finite_or(weights.headroom_weight, 1.0).max(0.0) * interval * damped
}

/// Urgency boost: `1 + urgencyBoostWeight * clamp((urgency - target)/target)`.
/// Requires healthy weekly headroom (defaulting to 100% when unreported).
pub(super) fn urgency_factor(
    urgency_pct_per_hour: Option<f64>,
    weekly_remaining_pct: Option<f64>,
    target_pct_per_hour: f64,
    weight: f64,
) -> f64 {
    let Some(urgency) = urgency_pct_per_hour.filter(|value| value.is_finite()) else {
        return 1.0;
    };
    if weekly_remaining_pct.unwrap_or(100.0) < 20.0 {
        return 1.0;
    }
    let target = finite_or(target_pct_per_hour, 1.0).max(f64::EPSILON);
    let excess = ((urgency - target) / target).clamp(0.0, 1.0);
    1.0 + finite_or(weight, 0.0).max(0.0) * excess
}

/// Burn-rate damping: `1 / (1 + weight * max(burn/max, 0))`.
pub(super) fn burn_rate_factor(
    burn_rate_pct_per_hour: Option<f64>,
    max_burn_rate_pct_per_hour: f64,
    weight: f64,
) -> f64 {
    let Some(burn) = burn_rate_pct_per_hour.filter(|value| value.is_finite()) else {
        return 1.0;
    };
    let max = finite_or(max_burn_rate_pct_per_hour, 1.0).max(f64::EPSILON);
    1.0 / (1.0 + finite_or(weight, 0.0).max(0.0) * (burn / max).max(0.0))
}

/// Effective cold-prompt unit cost after all matching windows.
pub(super) fn effective_cost_at(
    tier: &crate::config::DynamicTierConfig,
    dt: DateTime<Utc>,
) -> (f64, f64) {
    let mut cost = finite_or(tier.base_cost, 1.0).max(MIN_EFFECTIVE_UNIT_COST);
    let mut multiplier = 1.0_f64;
    // The last matching window wins: an entry that replaces the base cost is
    // applied before any multiplier of the same window, and later matching
    // windows intentionally override earlier ones (deterministic by config
    // order).
    for window in &tier.cost_windows {
        if !window.matches_utc(dt) {
            continue;
        }
        if let Some(override_cost) = window.base_cost_override {
            cost = finite_or(override_cost, 1.0).max(MIN_EFFECTIVE_UNIT_COST);
        }
        if let Some(window_multiplier) = window.multiplier {
            multiplier *= finite_or(window_multiplier, 1.0);
        }
    }
    (cost * multiplier, multiplier)
}

fn quota_gate_reason(
    config: &Config,
    tier: &str,
    snapshot: Option<&QuotaSnapshot>,
    dt: DateTime<Utc>,
) -> Option<&'static str> {
    let gate = config.router().tier_gates.get(tier)?;
    let hour = u8::try_from(dt.hour()).unwrap_or(0);
    let eff = gate.effective_at_utc_datetime(dt.weekday(), hour);
    let snapshot = snapshot?;
    if let (Some(base_floor), Some(remaining)) = (
        eff.min_interval_remaining_pct,
        snapshot.interval_remaining_pct,
    ) {
        let floor = tapered_interval_floor(
            base_floor,
            eff.min_interval_remaining_pct_at_reset.unwrap_or(0.0),
            snapshot.effective_interval_remains_ms(),
            eff.interval_reset_taper_window_ms,
        );
        if remaining < floor {
            return Some("interval_quota_reserve_floor");
        }
    }
    if let (Some(floor), Some(remaining)) =
        (eff.min_weekly_remaining_pct, snapshot.weekly_remaining_pct)
    {
        if remaining < floor {
            return Some("weekly_quota_reserve_floor");
        }
    }
    None
}

/// Score one tier. Missing config, quota source, or fresh snapshot yields
/// neutral defaults rather than an error.
#[allow(clippy::too_many_arguments)]
pub(super) fn score_tier(
    tier: &str,
    config: &Config,
    quota_tracker: &QuotaTracker,
    order: &DynamicOrderConfig,
    dt: DateTime<Utc>,
    prompt_tokens: u64,
    sticky_provider: Option<&str>,
) -> ScoredTier {
    let default_tier = crate::config::DynamicTierConfig {
        route: tier.to_string(),
        ..Default::default()
    };
    let tier_cfg = order.tier(tier).unwrap_or(&default_tier);
    let (mut effective_cost, window_cost_multiplier) = effective_cost_at(tier_cfg, dt);

    let sticky = sticky_provider.is_some_and(|provider| tier.split(',').next() == Some(provider));
    let sticky_fraction = if sticky {
        let full = finite_or(order.weights.sticky_full_tokens, 1.0);
        if full > 0.0 {
            (prompt_tokens as f64 / full).clamp(0.0, 1.0)
        } else {
            1.0
        }
    } else {
        0.0
    };
    if sticky && sticky_fraction > 0.0 {
        let discount = finite_or(tier_cfg.cache_read_discount, 0.0).clamp(0.0, 0.95);
        effective_cost *= (1.0 - sticky_fraction * discount).max(MIN_EFFECTIVE_UNIT_COST);
    }
    let effective_cost = effective_cost.max(MIN_EFFECTIVE_UNIT_COST);

    let snapshot = fresh_snapshot(config, quota_tracker, tier_cfg.quota_source.as_deref());
    let (headroom, urgency, burn) = match snapshot.as_ref() {
        Some(snapshot) => {
            let source = tier_cfg.quota_source.as_deref().unwrap_or_default();
            let interval_frac = snapshot.interval_remaining_pct.map(|pct| pct / 100.0);
            let weekly_frac = snapshot.weekly_remaining_pct.map(|pct| pct / 100.0);
            let target = tier_cfg
                .target_urgency_pct_per_hour
                .unwrap_or(order.weights.target_urgency_pct_per_hour);
            // A fresh snapshot that reports neither percentage carries no
            // headroom signal, so keep the factor neutral rather than
            // assuming full headroom.
            let headroom = if interval_frac.is_some() || weekly_frac.is_some() {
                headroom_factor(interval_frac, weekly_frac, &order.weights)
            } else {
                1.0
            };
            (
                headroom,
                urgency_factor(
                    quota_tracker.urgency_pct_per_hour(source),
                    snapshot.weekly_remaining_pct,
                    target,
                    order.weights.urgency_boost_weight,
                ),
                burn_rate_factor(
                    quota_tracker.burn_rate_pct_per_hour(source),
                    order.weights.max_burn_rate_pct_per_hour,
                    order.weights.burn_rate_penalty_weight,
                ),
            )
        }
        None => (1.0, 1.0, 1.0),
    };

    let cost_factor =
        1.0 / effective_cost.powf(finite_or(order.weights.cost_exponent, 1.0).max(0.0));
    let sticky_bonus = if sticky {
        finite_or(order.weights.sticky_bonus_max, 0.0).max(0.0) * sticky_fraction
    } else {
        0.0
    };
    let composite = finite_or(tier_cfg.base_weight, 1.0).max(0.0)
        * finite_or(cost_factor, 1.0)
        * finite_or(headroom, 1.0)
        * finite_or(urgency, 1.0)
        * finite_or(burn, 1.0)
        + sticky_bonus;

    let gate_reason = quota_gate_reason(config, tier, snapshot.as_ref(), dt);
    ScoredTier {
        tier: tier.to_string(),
        eligible: gate_reason.is_none(),
        gate_reason: gate_reason.map(str::to_string),
        base_weight: finite_or(tier_cfg.base_weight, 1.0),
        window_cost_multiplier: finite_or(window_cost_multiplier, 1.0),
        effective_unit_cost: effective_cost,
        headroom_factor: finite_or(headroom, 1.0),
        urgency_factor: finite_or(urgency, 1.0),
        burn_rate_factor: finite_or(burn, 1.0),
        sticky_bonus,
        composite_score: finite_or(composite, 0.0),
        effective_rank: None,
    }
}

/// Score every effective backend tier for a state snapshot (no request
/// workload, no sticky provider).
pub(super) fn score_all_tiers(
    config: &Config,
    quota_tracker: &QuotaTracker,
    dt: DateTime<Utc>,
) -> Vec<ScoredTier> {
    // Score with documented defaults when `Router.dynamicOrder` is absent so
    // `/v1/routing/state` always explains every effective tier.
    let order = config.router().dynamic_order.clone().unwrap_or_default();
    let mut scored: Vec<ScoredTier> = config
        .backend_tiers()
        .iter()
        .map(|tier| score_tier(tier, config, quota_tracker, &order, dt, 0, None))
        .collect();
    // Present live scores in effective order so `effective_rank` matches the
    // vector position for eligible tiers. Ineligible tiers sort last.
    scored.sort_by(|a, b| {
        b.eligible
            .cmp(&a.eligible)
            .then_with(|| {
                b.composite_score
                    .partial_cmp(&a.composite_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.tier.cmp(&b.tier))
    });
    assign_effective_ranks(&mut scored);
    scored
}

fn assign_effective_ranks(scored: &mut [ScoredTier]) {
    let mut rank = 0_usize;
    for entry in scored.iter_mut() {
        if entry.eligible {
            rank += 1;
            entry.effective_rank = Some(rank);
        } else {
            entry.effective_rank = None;
        }
    }
}

/// Apply the scorer to a candidate list, preserving the pinned prefix.
/// Returns `None` when `Router.dynamicOrder` is absent or disabled.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_dynamic_order(
    config: &Config,
    quota_tracker: &QuotaTracker,
    ordered: &[(String, String)],
    pinned_prefix_len: usize,
    dt: DateTime<Utc>,
    prompt_tokens: u64,
    sticky_provider: Option<&str>,
) -> Option<DynamicOrderOutcome> {
    let order = config
        .router()
        .dynamic_order
        .as_ref()
        .filter(|order| order.enabled)?;
    let mut entries: Vec<(ScoredTier, String)> = ordered
        .iter()
        .map(|(tier, tier_name)| {
            (
                score_tier(
                    tier,
                    config,
                    quota_tracker,
                    order,
                    dt,
                    prompt_tokens,
                    sticky_provider,
                ),
                tier_name.clone(),
            )
        })
        .collect();

    let split = pinned_prefix_len.min(entries.len());
    let (_, tail) = entries.split_at_mut(split);
    let mut sorted_tail = tail.to_vec();
    sorted_tail.sort_by(|a, b| {
        b.0.eligible
            .cmp(&a.0.eligible)
            .then_with(|| {
                b.0.composite_score
                    .partial_cmp(&a.0.composite_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.0.tier.cmp(&b.0.tier))
    });
    tail.clone_from_slice(&sorted_tail);

    let reordered = entries
        .iter()
        .enumerate()
        .any(|(idx, (scored, _))| scored.tier != ordered[idx].0);
    let cache_bonus = entries
        .iter()
        .map(|(scored, _)| scored.sticky_bonus)
        .fold(0.0_f64, f64::max);
    let mut scored: Vec<ScoredTier> = entries.iter().map(|(scored, _)| scored.clone()).collect();
    assign_effective_ranks(&mut scored);
    let ordered = entries
        .into_iter()
        .map(|(scored, tier_name)| (scored.tier, tier_name))
        .collect();
    Some(DynamicOrderOutcome {
        ordered,
        scored,
        reordered,
        cache_bonus,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DynamicCostWindow;

    fn at(iso: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(iso)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn weights() -> DynamicScorerWeights {
        DynamicScorerWeights::default()
    }

    #[test]
    fn headroom_defaults_missing_fields_to_full_and_damps_scarcity() {
        let weights = weights();
        assert_eq!(headroom_factor(None, None, &weights), 2.0);
        let healthy = headroom_factor(Some(0.8), Some(0.8), &weights);
        assert!((healthy - 1.64).abs() < 1e-9, "{healthy}");
        let scarce = headroom_factor(Some(0.8), Some(0.2), &weights);
        assert!((scarce - 1.16).abs() < 1e-9, "{scarce}");
        let clamped = headroom_factor(Some(5.0), Some(-1.0), &weights);
        assert_eq!(clamped, 1.0);
    }

    #[test]
    fn urgency_boost_requires_healthy_weekly_headroom_and_is_bounded() {
        assert_eq!(urgency_factor(None, Some(80.0), 20.0, 0.5), 1.0);
        assert_eq!(urgency_factor(Some(10.0), Some(80.0), 20.0, 0.5), 1.0);
        assert_eq!(urgency_factor(Some(30.0), Some(10.0), 20.0, 0.5), 1.0);
        assert_eq!(urgency_factor(Some(30.0), None, 20.0, 0.5), 1.25);
        // 5x the target clamps to the full weight instead of running away.
        assert_eq!(urgency_factor(Some(100.0), Some(80.0), 20.0, 0.5), 1.5);
    }

    #[test]
    fn burn_rate_damping_is_reciprocal_and_ignores_missing_telemetry() {
        assert_eq!(burn_rate_factor(None, 50.0, 0.5), 1.0);
        assert_eq!(burn_rate_factor(Some(0.0), 50.0, 0.5), 1.0);
        assert_eq!(burn_rate_factor(Some(50.0), 50.0, 0.5), 1.0 / 1.5);
        assert_eq!(burn_rate_factor(Some(100.0), 50.0, 0.5), 1.0 / 2.0);
    }

    #[test]
    fn effective_cost_applies_base_override_then_multiplier() {
        let single = crate::config::DynamicTierConfig {
            base_cost: 1.0,
            cost_windows: vec![DynamicCostWindow {
                all_day: true,
                base_cost_override: Some(0.25),
                multiplier: Some(2.0),
                ..Default::default()
            }],
            ..Default::default()
        };
        let (cost, multiplier) = effective_cost_at(&single, at("2026-12-22T12:00:00Z"));
        assert!((cost - 0.5).abs() < 1e-9, "{cost}");
        assert!((multiplier - 2.0).abs() < 1e-9, "{multiplier}");

        // Later matching windows override earlier ones deterministically.
        let layered = crate::config::DynamicTierConfig {
            base_cost: 1.0,
            cost_windows: vec![
                DynamicCostWindow {
                    all_day: true,
                    base_cost_override: Some(0.75),
                    ..Default::default()
                },
                DynamicCostWindow {
                    all_day: true,
                    base_cost_override: Some(0.25),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let (cost, _) = effective_cost_at(&layered, at("2026-12-22T12:00:00Z"));
        assert!((cost - 0.25).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn effective_cost_floors_zero_and_ignores_non_matching_windows() {
        let tier = crate::config::DynamicTierConfig {
            base_cost: 0.0,
            cost_windows: vec![DynamicCostWindow {
                start_hour_utc: 1,
                end_hour_utc: 2,
                multiplier: Some(0.5),
                ..Default::default()
            }],
            ..Default::default()
        };
        let (cost, multiplier) = effective_cost_at(&tier, at("2026-12-22T12:00:00Z"));
        assert_eq!(cost, MIN_EFFECTIVE_UNIT_COST);
        assert_eq!(multiplier, 1.0);
    }

    fn config_with_order(order: serde_json::Value) -> Config {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let payload = serde_json::json!({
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
                    "models": ["MiniMax-M4"]
                }
            ],
            "Router": {
                "default": "zai,glm-5.4",
                "tiers": ["zai,glm-5.4", "minimax,MiniMax-M4"],
                "dynamicOrder": order
            }
        });
        std::fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();
        Config::from_file(path.to_str().unwrap()).expect("valid test config")
    }

    fn enabled_order(zai_cost: f64, minimax_cost: f64) -> serde_json::Value {
        serde_json::json!({
            "enabled": true,
            "tiers": [
                {"route": "zai,glm-5.4", "baseCost": zai_cost},
                {"route": "minimax,MiniMax-M4", "baseCost": minimax_cost}
            ]
        })
    }

    fn candidates() -> Vec<(String, String)> {
        vec![
            ("zai,glm-5.4".to_string(), "zai".to_string()),
            ("minimax,MiniMax-M4".to_string(), "minimax".to_string()),
        ]
    }

    #[test]
    fn apply_prefers_cheaper_tier_and_reports_the_reorder() {
        let config = config_with_order(enabled_order(1.0, 0.25));
        let tracker = QuotaTracker::new();
        let outcome = apply_dynamic_order(
            &config,
            &tracker,
            &candidates(),
            0,
            at("2026-12-22T12:00:00Z"),
            1_000,
            None,
        )
        .expect("enabled dynamic order applies");
        assert_eq!(outcome.ordered[0].0, "minimax,MiniMax-M4");
        assert!(outcome.reordered);
        assert_eq!(outcome.scored[0].effective_rank, Some(1));
        assert_eq!(outcome.scored[1].effective_rank, Some(2));
        assert_eq!(outcome.cache_bonus, 0.0);
    }

    #[test]
    fn pinned_prefix_is_never_moved() {
        let config = config_with_order(enabled_order(1.0, 0.25));
        let tracker = QuotaTracker::new();
        let outcome = apply_dynamic_order(
            &config,
            &tracker,
            &candidates(),
            1,
            at("2026-12-22T12:00:00Z"),
            1_000,
            None,
        )
        .expect("enabled dynamic order applies");
        assert_eq!(outcome.ordered[0].0, "zai,glm-5.4");
        assert!(!outcome.reordered);
    }

    #[test]
    fn sticky_cache_affinity_promotes_the_warm_tier() {
        let config = config_with_order(enabled_order(0.6, 0.5));
        let tracker = QuotaTracker::new();
        let cold = apply_dynamic_order(
            &config,
            &tracker,
            &candidates(),
            0,
            at("2026-12-22T12:00:00Z"),
            150_000,
            None,
        )
        .unwrap();
        assert_eq!(cold.ordered[0].0, "minimax,MiniMax-M4");

        let sticky = apply_dynamic_order(
            &config,
            &tracker,
            &candidates(),
            0,
            at("2026-12-22T12:00:00Z"),
            150_000,
            Some("zai"),
        )
        .unwrap();
        assert_eq!(sticky.ordered[0].0, "zai,glm-5.4");
        assert!(
            (sticky.cache_bonus - 0.35).abs() < 1e-9,
            "{}",
            sticky.cache_bonus
        );
    }

    #[test]
    fn disabled_order_is_a_no_op() {
        let config = config_with_order(serde_json::json!({"enabled": false}));
        let tracker = QuotaTracker::new();
        assert!(apply_dynamic_order(
            &config,
            &tracker,
            &candidates(),
            0,
            at("2026-12-22T12:00:00Z"),
            1_000,
            None
        )
        .is_none());
    }

    #[test]
    fn sticky_cache_discount_scales_with_prompt_tokens() {
        let config = config_with_order(serde_json::json!({
            "enabled": true,
            "tiers": [
                {"route": "zai,glm-5.4", "baseCost": 1.0, "cacheReadDiscount": 0.7609},
                {"route": "minimax,MiniMax-M4", "baseCost": 1.0, "cacheReadDiscount": 0.80}
            ]
        }));
        let tracker = QuotaTracker::new();
        let fresh = apply_dynamic_order(
            &config,
            &tracker,
            &candidates(),
            0,
            at("2026-12-22T12:00:00Z"),
            0,
            Some("zai"),
        )
        .unwrap();
        let zai_fresh = fresh
            .scored
            .iter()
            .find(|s| s.tier == "zai,glm-5.4")
            .unwrap();
        assert!((zai_fresh.effective_unit_cost - 1.0).abs() < 1e-9);
        assert_eq!(zai_fresh.sticky_bonus, 0.0);

        let warm = apply_dynamic_order(
            &config,
            &tracker,
            &candidates(),
            0,
            at("2026-12-22T12:00:00Z"),
            150_000,
            Some("zai"),
        )
        .unwrap();
        let zai_warm = warm
            .scored
            .iter()
            .find(|s| s.tier == "zai,glm-5.4")
            .unwrap();
        assert!((zai_warm.effective_unit_cost - 0.2391).abs() < 1e-9);
        assert!((zai_warm.sticky_bonus - 0.35).abs() < 1e-9);
    }

    #[test]
    fn default_alias_unpins_slot_zero_while_explicit_direct_pin_stays_pinned() {
        use crate::router::strict_model::ResolvedModel;
        let config = config_with_order(enabled_order(1.0, 0.25));
        let ordered = candidates();
        let alias = ResolvedModel {
            client_model: "ccr-primary".to_string(),
            requested_model: "zai,glm-5.4".to_string(),
            strict: None,
        };
        assert_eq!(
            super::super::selection::dynamic_pinned_prefix_len(&config, &alias, &ordered, 1),
            0
        );
        let direct = ResolvedModel {
            client_model: "zai,glm-5.4".to_string(),
            requested_model: "zai,glm-5.4".to_string(),
            strict: None,
        };
        assert_eq!(
            super::super::selection::dynamic_pinned_prefix_len(&config, &direct, &ordered, 1),
            1
        );
    }
}
