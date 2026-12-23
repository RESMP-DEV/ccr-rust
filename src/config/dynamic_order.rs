// SPDX-License-Identifier: AGPL-3.0-or-later
//! Configuration for the dynamic utilization- and peak/off-peak-aware tier
//! scorer (Pass 1B).
//!
//! The scorer is opt-in (`Router.dynamicOrder.enabled`, default `false`). It
//! ranks otherwise-eligible tiers by a deterministic composite of configured
//! base weight, effective unit cost (including UTC cost windows), live quota
//! headroom, burn-down urgency, rolling burn rate, and a KV-cache stickiness
//! bonus. Missing or stale quota telemetry is neutral (`1.0`), never a
//! fail-closed gate.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use chrono::{Datelike, Timelike};

use super::types::parse_utc_weekday;

/// Current configuration schema understood by this build.
pub const CONFIG_SCHEMA_VERSION: u32 = 1;

fn default_base_weight() -> f64 {
    1.0
}

fn default_base_cost() -> f64 {
    1.0
}

fn default_cost_exponent() -> f64 {
    1.0
}

fn default_headroom_weight() -> f64 {
    1.0
}

fn default_weekly_scarcity_power() -> f64 {
    1.0
}

fn default_urgency_boost_weight() -> f64 {
    0.5
}

fn default_target_urgency_pct_per_hour() -> f64 {
    20.0
}

fn default_burn_rate_penalty_weight() -> f64 {
    0.5
}

fn default_max_burn_rate_pct_per_hour() -> f64 {
    50.0
}

fn default_sticky_bonus_max() -> f64 {
    0.35
}

fn default_sticky_full_tokens() -> f64 {
    150_000.0
}

/// Optimized tier-ordering policy and its scoring knobs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DynamicOrderConfig {
    /// Disabled by default: the ordinary tier chain is used unchanged.
    pub enabled: bool,
    #[serde(default)]
    pub tiers: Vec<DynamicTierConfig>,
    #[serde(default)]
    pub weights: DynamicScorerWeights,
    #[serde(flatten, default, skip_serializing)]
    pub unknown_fields: BTreeMap<String, serde_json::Value>,
}

impl DynamicOrderConfig {
    /// Per-tier parameters keyed by the exact `provider,model` route.
    pub fn tier(&self, route: &str) -> Option<&DynamicTierConfig> {
        self.tiers.iter().find(|tier| tier.route == route)
    }
}

/// One dynamically ordered tier candidate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DynamicTierConfig {
    /// Exact `provider,model` route this entry parameterizes.
    pub route: String,
    /// Optional `Router.quotaSources` key supplying live headroom telemetry.
    pub quota_source: Option<String>,
    /// Relative static preference for this tier. Must be finite and `> 0`.
    pub base_weight: f64,
    /// Relative unit cost of a cold prompt on this tier (`0.25`, `0.50`,
    /// `1.00`, ...). Must be finite and `> 0`.
    pub base_cost: f64,
    /// Fraction of the cold-prompt cost saved on a warm KV-cache read.
    /// `0.90` means a cached read costs 10% of a cold prompt. Range
    /// `0.0..=0.95`.
    pub cache_read_discount: f64,
    /// Optional per-tier urgency target overriding the scorer default.
    pub target_urgency_pct_per_hour: Option<f64>,
    /// Optional UTC weekday/hour and date-effective cost overrides.
    pub cost_windows: Vec<DynamicCostWindow>,
    #[serde(flatten, default, skip_serializing)]
    pub unknown_fields: BTreeMap<String, serde_json::Value>,
}

impl Default for DynamicTierConfig {
    fn default() -> Self {
        Self {
            route: String::new(),
            quota_source: None,
            base_weight: default_base_weight(),
            base_cost: default_base_cost(),
            cache_read_discount: 0.0,
            target_urgency_pct_per_hour: None,
            cost_windows: Vec::new(),
            unknown_fields: BTreeMap::new(),
        }
    }
}

/// One UTC cost window for a dynamically ordered tier.
///
/// Hours are half-open: `startHourUtc` is inclusive and `endHourUtc` is
/// exclusive. `startHourUtc == endHourUtc` matches nothing unless `allDay`
/// is set. `endHourUtc == 24` is the explicit full-day form and is only valid
/// with `startHourUtc == 0`; `allDay` is the unambiguous alternative for
/// weekend-wide windows.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DynamicCostWindow {
    /// Optional UTC weekdays this window applies to. Canonical three-letter
    /// names (`mon`..`sun`), case-insensitive. Absent or empty means every
    /// day.
    pub days_of_week: Option<Vec<String>>,
    pub start_hour_utc: u8,
    pub end_hour_utc: u8,
    /// Match all 24 hours on matching weekdays, ignoring the hour bounds.
    pub all_day: bool,
    /// Optional RFC-3339 lower bound (inclusive).
    pub effective_from_utc: Option<String>,
    /// Optional RFC-3339 upper bound (exclusive).
    pub effective_until_utc: Option<String>,
    /// Scales the effective unit cost while this window matches.
    pub multiplier: Option<f64>,
    /// Replaces the tier's base cost while this window matches.
    pub base_cost_override: Option<f64>,
    #[serde(flatten, default, skip_serializing)]
    pub unknown_fields: BTreeMap<String, serde_json::Value>,
}

impl DynamicCostWindow {
    /// Does this window apply at `dt`?
    ///
    /// The effective range is half-open (`effectiveFromUtc <= dt <
    /// effectiveUntilUtc`). Weekdays use the same wrap-around convention as
    /// `TierGateWindowOverride`: for a window that crosses midnight, hours
    /// before `endHourUtc` belong to the weekday on which the window started.
    /// Invalid timestamp strings match nothing rather than panicking; config
    /// validation rejects them at load time.
    pub fn matches_utc(&self, dt: chrono::DateTime<chrono::Utc>) -> bool {
        if let Some(raw) = self.effective_from_utc.as_deref() {
            match chrono::DateTime::parse_from_rfc3339(raw) {
                Ok(from) if from.fixed_offset() <= dt => {}
                _ => return false,
            }
        }
        if let Some(raw) = self.effective_until_utc.as_deref() {
            match chrono::DateTime::parse_from_rfc3339(raw) {
                Ok(until) if dt < until.fixed_offset() => {}
                _ => return false,
            }
        }
        let hour = u8::try_from(dt.hour()).unwrap_or(0);
        let weekday = dt.weekday();
        let target_day = if self.all_day
            || self.start_hour_utc < self.end_hour_utc
            || hour >= self.start_hour_utc
        {
            weekday
        } else {
            previous_weekday(weekday)
        };
        if let Some(days) = self.days_of_week.as_ref().filter(|days| !days.is_empty()) {
            let allowed = days
                .iter()
                .any(|name| parse_utc_weekday(name).is_some_and(|day| day == target_day));
            if !allowed {
                return false;
            }
        }
        if self.all_day {
            return true;
        }
        if self.start_hour_utc == self.end_hour_utc {
            return false;
        }
        if self.start_hour_utc < self.end_hour_utc {
            hour >= self.start_hour_utc && hour < self.end_hour_utc
        } else {
            hour >= self.start_hour_utc || hour < self.end_hour_utc
        }
    }
}

fn previous_weekday(weekday: chrono::Weekday) -> chrono::Weekday {
    use chrono::Weekday;
    match weekday {
        Weekday::Mon => Weekday::Sun,
        Weekday::Tue => Weekday::Mon,
        Weekday::Wed => Weekday::Tue,
        Weekday::Thu => Weekday::Wed,
        Weekday::Fri => Weekday::Thu,
        Weekday::Sat => Weekday::Fri,
        Weekday::Sun => Weekday::Sat,
    }
}

/// Relative weights for the deterministic dynamic tier score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DynamicScorerWeights {
    /// Exponent applied to effective unit cost before inversion.
    pub cost_exponent: f64,
    /// Linear weight on fresh interval/weekly headroom.
    pub headroom_weight: f64,
    /// Power applied to weekly remaining fraction (scarcity damping).
    pub weekly_scarcity_power: f64,
    /// Smooth boost weight once urgency exceeds the target.
    pub urgency_boost_weight: f64,
    /// Default urgency target (`%`/hour) when a tier does not override it.
    pub target_urgency_pct_per_hour: f64,
    /// Weight of the rolling burn-rate penalty.
    pub burn_rate_penalty_weight: f64,
    /// Burn rate (`%`/hour) at which the penalty reaches its weight.
    pub max_burn_rate_pct_per_hour: f64,
    /// Maximum additive KV-cache stickiness bonus.
    pub sticky_bonus_max: f64,
    /// Prompt tokens at which the stickiness bonus reaches its maximum.
    pub sticky_full_tokens: f64,
    #[serde(flatten, default, skip_serializing)]
    pub unknown_fields: BTreeMap<String, serde_json::Value>,
}

impl Default for DynamicScorerWeights {
    fn default() -> Self {
        Self {
            cost_exponent: default_cost_exponent(),
            headroom_weight: default_headroom_weight(),
            weekly_scarcity_power: default_weekly_scarcity_power(),
            urgency_boost_weight: default_urgency_boost_weight(),
            target_urgency_pct_per_hour: default_target_urgency_pct_per_hour(),
            burn_rate_penalty_weight: default_burn_rate_penalty_weight(),
            max_burn_rate_pct_per_hour: default_max_burn_rate_pct_per_hour(),
            sticky_bonus_max: default_sticky_bonus_max(),
            sticky_full_tokens: default_sticky_full_tokens(),
            unknown_fields: BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    fn at(iso: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(iso)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn disabled_by_default_with_documented_weight_defaults() {
        let config = DynamicOrderConfig::default();
        assert!(!config.enabled);
        let weights = config.weights;
        assert_eq!(weights.cost_exponent, 1.0);
        assert_eq!(weights.headroom_weight, 1.0);
        assert_eq!(weights.weekly_scarcity_power, 1.0);
        assert_eq!(weights.urgency_boost_weight, 0.5);
        assert_eq!(weights.target_urgency_pct_per_hour, 20.0);
        assert_eq!(weights.burn_rate_penalty_weight, 0.5);
        assert_eq!(weights.max_burn_rate_pct_per_hour, 50.0);
        assert_eq!(weights.sticky_bonus_max, 0.35);
        assert_eq!(weights.sticky_full_tokens, 150_000.0);
    }

    #[test]
    fn deserializes_camel_case_and_captures_unknown_fields() {
        let raw = serde_json::json!({
            "enabled": true,
            "tiers": [{
                "route": "zai,glm-5.4",
                "quotaSource": "zai_plan",
                "baseWeight": 1.5,
                "baseCost": 0.5,
                "cacheReadDiscount": 0.9,
                "targetUrgencyPctPerHour": 12.0,
                "costWindows": [{
                    "daysOfWeek": ["sat", "SUN"],
                    "startHourUtc": 0,
                    "endHourUtc": 24,
                    "multiplier": 0.5,
                    "mystery": 1
                }],
                "extra": true
            }],
            "weights": {"costExponent": 0.75, "unknownKnob": 2},
            "leftover": "x"
        });
        let config: DynamicOrderConfig = serde_json::from_value(raw).unwrap();
        assert!(config.enabled);
        assert_eq!(config.unknown_fields.len(), 1);
        assert_eq!(config.weights.cost_exponent, 0.75);
        assert_eq!(config.weights.unknown_fields.len(), 1);
        let tier = config.tier("zai,glm-5.4").unwrap();
        assert_eq!(tier.base_weight, 1.5);
        assert_eq!(tier.base_cost, 0.5);
        assert_eq!(tier.cache_read_discount, 0.9);
        assert_eq!(tier.target_urgency_pct_per_hour, Some(12.0));
        assert_eq!(tier.unknown_fields.len(), 1);
        assert_eq!(tier.cost_windows[0].unknown_fields.len(), 1);
    }

    #[test]
    fn cost_window_matches_all_day_weekend_and_wrap_around_hours() {
        let weekend = DynamicCostWindow {
            days_of_week: Some(vec!["sat".into(), "sun".into()]),
            all_day: true,
            ..Default::default()
        };
        assert!(weekend.matches_utc(at("2026-12-19T00:00:00Z"))); // Sat
        assert!(weekend.matches_utc(at("2026-12-20T23:59:59Z"))); // Sun
        assert!(!weekend.matches_utc(at("2026-12-21T00:00:00Z"))); // Mon

        let full_day = DynamicCostWindow {
            start_hour_utc: 0,
            end_hour_utc: 24,
            ..Default::default()
        };
        assert!(full_day.matches_utc(at("2026-12-22T00:00:00Z")));
        assert!(full_day.matches_utc(at("2026-12-22T23:59:59Z")));

        let wrapping = DynamicCostWindow {
            start_hour_utc: 22,
            end_hour_utc: 2,
            ..Default::default()
        };
        assert!(wrapping.matches_utc(at("2026-12-22T22:00:00Z")));
        assert!(wrapping.matches_utc(at("2026-12-22T23:30:00Z")));
        assert!(wrapping.matches_utc(at("2026-12-23T01:59:59Z")));
        assert!(!wrapping.matches_utc(at("2026-12-23T02:00:00Z")));
        assert!(!wrapping.matches_utc(at("2026-12-22T21:59:59Z")));
    }

    #[test]
    fn cost_window_honors_effective_range_and_exclusive_end() {
        let window = DynamicCostWindow {
            all_day: true,
            effective_from_utc: Some("2026-12-24T00:00:00Z".into()),
            effective_until_utc: Some("2026-12-25T00:00:00Z".into()),
            ..Default::default()
        };
        assert!(!window.matches_utc(at("2026-12-23T23:59:59Z")));
        assert!(window.matches_utc(at("2026-12-24T00:00:00Z")));
        assert!(!window.matches_utc(at("2026-12-25T00:00:00Z")));

        let invalid = DynamicCostWindow {
            all_day: true,
            effective_from_utc: Some("not-a-timestamp".into()),
            ..Default::default()
        };
        assert!(!invalid.matches_utc(at("2026-12-24T00:00:00Z")));
    }

    #[test]
    fn empty_hours_match_nothing_unless_all_day() {
        let empty = DynamicCostWindow::default();
        assert!(!empty.matches_utc(at("2026-12-22T12:00:00Z")));
        let all_day = DynamicCostWindow {
            all_day: true,
            ..Default::default()
        };
        assert!(all_day.matches_utc(at("2026-12-22T12:00:00Z")));
    }
}
