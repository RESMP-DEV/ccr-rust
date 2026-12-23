// SPDX-License-Identifier: AGPL-3.0-or-later
//! First-class routing telemetry for the dynamic tier scorer.
//!
//! [`RoutingTelemetry`] keeps a bounded ring buffer of recent routing
//! decisions plus cumulative per-tier counters. It is shared as an `Arc` on
//! [`AppState`] so every request path can record without plumbing a handle
//! through the tier cascade, and `/v1/routing/state` exposes a deterministic
//! snapshot for operators and regression probes.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use axum::{extract::State, response::IntoResponse, Json};
use chrono::{DateTime, Datelike, Timelike, Utc};
use parking_lot::Mutex;
use serde::Serialize;

use crate::config::Config;
use crate::quota::QuotaTracker;

use super::dynamic_order::{self, ScoredTier};
use super::types::AppState;

/// Maximum number of routing decisions retained in the ring buffer.
pub const MAX_RECENT_DECISIONS: usize = 200;

/// Cumulative per-tier routing counters since process start.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct TierRoutingCounters {
    pub selected_first: u64,
    pub dynamic_reordered: u64,
    pub sticky_affinity_hit: u64,
    pub gated_out: u64,
    pub admission_deferred: u64,
    pub served_success: u64,
    pub served_failure: u64,
}

/// One retained routing decision.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct DecisionRecord {
    pub timestamp_utc: String,
    pub req_id: String,
    pub requested_model: String,
    pub prompt_tokens: u64,
    pub sticky_tier: Option<String>,
    pub cache_bonus: f64,
    pub ordered_tiers: Vec<ScoredTier>,
    pub served_tier: Option<String>,
    /// `pending`, `success`, or `failure`.
    pub outcome: String,
}

#[derive(Debug, Default)]
struct TelemetryState {
    decisions: VecDeque<DecisionRecord>,
    counters: BTreeMap<String, TierRoutingCounters>,
}

/// Thread-safe routing decision and counter store. Cheap to share through
/// `Arc<RoutingTelemetry>`; every method takes `&self`.
#[derive(Debug, Default)]
pub struct RoutingTelemetry {
    state: Mutex<TelemetryState>,
}

impl RoutingTelemetry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one routing decision. `sticky_tier` is the tier that received
    /// the KV-cache affinity bonus, when any. `selected_first` counts the
    /// decision leader; `dynamic_reordered` counts decisions where dynamic
    /// ordering changed the candidate order and this tier became the leader.
    #[allow(clippy::too_many_arguments)]
    pub fn record_decision(
        &self,
        req_id: &str,
        requested_model: &str,
        prompt_tokens: u64,
        sticky_tier: Option<&str>,
        cache_bonus: f64,
        ordered_tiers: Vec<ScoredTier>,
        reordered: bool,
        timestamp_utc: DateTime<Utc>,
    ) {
        let mut state = self.state.lock();
        if let Some(first) = ordered_tiers.first() {
            state
                .counters
                .entry(first.tier.clone())
                .or_default()
                .selected_first += 1;
            if reordered {
                state
                    .counters
                    .entry(first.tier.clone())
                    .or_default()
                    .dynamic_reordered += 1;
            }
        }
        if let Some(sticky) = sticky_tier {
            state
                .counters
                .entry(sticky.to_string())
                .or_default()
                .sticky_affinity_hit += 1;
        }
        state.decisions.push_back(DecisionRecord {
            timestamp_utc: timestamp_utc.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            req_id: req_id.to_string(),
            requested_model: requested_model.to_string(),
            prompt_tokens,
            sticky_tier: sticky_tier.map(str::to_string),
            cache_bonus,
            ordered_tiers,
            served_tier: None,
            outcome: "pending".to_string(),
        });
        while state.decisions.len() > MAX_RECENT_DECISIONS {
            state.decisions.pop_front();
        }
    }

    /// Attach the terminal outcome to the newest matching decision and bump
    /// the served tier's success/failure counter.
    pub fn record_outcome(&self, req_id: &str, served_tier: &str, success: bool) {
        let mut state = self.state.lock();
        if let Some(record) = state
            .decisions
            .iter_mut()
            .rev()
            .find(|record| record.req_id == req_id)
        {
            record.served_tier = Some(served_tier.to_string());
            record.outcome = if success { "success" } else { "failure" }.to_string();
        }
        let counters = state.counters.entry(served_tier.to_string()).or_default();
        if success {
            counters.served_success += 1;
        } else {
            counters.served_failure += 1;
        }
    }

    /// Record that a tier was skipped by its configured gate.
    pub fn record_gated_out(&self, tier: &str) {
        self.state
            .lock()
            .counters
            .entry(tier.to_string())
            .or_default()
            .gated_out += 1;
    }

    /// Record that a tier deferred this request because admission was full.
    pub fn record_admission_deferred(&self, tier: &str) {
        self.state
            .lock()
            .counters
            .entry(tier.to_string())
            .or_default()
            .admission_deferred += 1;
    }

    /// Snapshot of the cumulative per-tier counters.
    pub fn counters_snapshot(&self) -> BTreeMap<String, TierRoutingCounters> {
        self.state.lock().counters.clone()
    }

    /// Retained decisions, newest first.
    pub fn recent_decisions(&self) -> Vec<DecisionRecord> {
        self.state.lock().decisions.iter().rev().cloned().collect()
    }

    /// Build the `/v1/routing/state` payload at `dt`.
    pub fn snapshot_json(
        &self,
        state: &AppState,
        config: &Config,
        dt: DateTime<Utc>,
    ) -> serde_json::Value {
        let quota_sources = quota_sources_json(&state.quota_tracker, config);
        let live_tier_scores = live_tier_scores_json(state, config, dt);
        let counters = self.counters_snapshot();
        let recent_decisions = self.recent_decisions();
        serde_json::json!({
            "utc_now": dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "utc_weekday": weekday_name(dt.weekday()),
            "utc_hour": dt.hour(),
            "build_sha": option_env!("BUILD_SHA").unwrap_or("unknown"),
            "config_schema_version": crate::config::CONFIG_SCHEMA_VERSION,
            "policy_sha256": config.router().policy_sha256.clone(),
            "quota_sources": quota_sources,
            "live_tier_scores": live_tier_scores,
            "counters": counters,
            "recent_decisions": recent_decisions,
        })
    }
}

fn weekday_name(weekday: chrono::Weekday) -> &'static str {
    use chrono::Weekday;
    match weekday {
        Weekday::Mon => "mon",
        Weekday::Tue => "tue",
        Weekday::Wed => "wed",
        Weekday::Thu => "thu",
        Weekday::Fri => "fri",
        Weekday::Sat => "sat",
        Weekday::Sun => "sun",
    }
}

fn quota_sources_json(tracker: &QuotaTracker, config: &Config) -> serde_json::Value {
    let mut sources = serde_json::Map::new();
    let mut names: Vec<&String> = config.router().quota_sources.keys().collect();
    names.sort();
    for name in names {
        let source = &config.router().quota_sources[name];
        let stale_after = Duration::from_millis(source.stale_after_ms);
        let telemetry = tracker.telemetry(name);
        let fresh_snapshot = tracker.snapshot_if_fresh(name, stale_after);
        let age_ms = telemetry
            .as_ref()
            .and_then(|telemetry| telemetry.captured_at)
            .map(|captured| captured.elapsed().as_millis() as u64);
        let fresh = match telemetry
            .as_ref()
            .and_then(|telemetry| telemetry.captured_at)
        {
            Some(captured) => captured.elapsed() <= stale_after,
            None => fresh_snapshot.is_some(),
        };
        let interval_remaining_pct = telemetry
            .as_ref()
            .and_then(|telemetry| telemetry.interval_remaining_pct)
            .or_else(|| {
                fresh_snapshot
                    .as_ref()
                    .and_then(|snap| snap.interval_remaining_pct)
            });
        let weekly_remaining_pct = telemetry
            .as_ref()
            .and_then(|telemetry| telemetry.weekly_remaining_pct)
            .or_else(|| {
                fresh_snapshot
                    .as_ref()
                    .and_then(|snap| snap.weekly_remaining_pct)
            });
        let interval_remains_ms = telemetry
            .as_ref()
            .and_then(|telemetry| telemetry.interval_remains_ms)
            .map(|ms| ms.saturating_sub(age_ms.unwrap_or(0)))
            .or_else(|| {
                fresh_snapshot
                    .as_ref()
                    .and_then(|snap| snap.effective_interval_remains_ms())
            });
        sources.insert(
            name.clone(),
            serde_json::json!({
                "fresh": fresh,
                "age_ms": age_ms,
                "interval_remaining_pct": interval_remaining_pct,
                "weekly_remaining_pct": weekly_remaining_pct,
                "interval_remains_ms": interval_remains_ms,
                "urgency_pct_per_hour": telemetry
                    .as_ref()
                    .map(|telemetry| telemetry.urgency_pct_per_hour),
                "burn_rate_pct_per_hour": telemetry
                    .as_ref()
                    .map(|telemetry| telemetry.burn_rate_pct_per_hour),
                "sample_count": telemetry
                    .as_ref()
                    .map(|telemetry| telemetry.sample_count)
                    .unwrap_or(0),
            }),
        );
    }
    serde_json::Value::Object(sources)
}

fn live_tier_scores_json(
    state: &AppState,
    config: &Config,
    dt: DateTime<Utc>,
) -> serde_json::Value {
    let scored = dynamic_order::score_all_tiers(config, &state.quota_tracker, dt);
    serde_json::Value::Array(
        scored
            .into_iter()
            .map(|scored| {
                let admission = state.admission_tracker.inflight_and_limit(&scored.tier);
                serde_json::json!({
                    "tier": scored.tier,
                    "eligible": scored.eligible,
                    "gate_reason": scored.gate_reason,
                    "base_weight": scored.base_weight,
                    "window_cost_multiplier": scored.window_cost_multiplier,
                    "effective_unit_cost": scored.effective_unit_cost,
                    "headroom_factor": scored.headroom_factor,
                    "urgency_factor": scored.urgency_factor,
                    "burn_rate_factor": scored.burn_rate_factor,
                    "composite_score": scored.composite_score,
                    "effective_rank": scored.effective_rank,
                    "admission_inflight": admission.map(|(inflight, _)| inflight),
                    "admission_limit": admission.map(|(_, limit)| limit),
                    "rate_limited": state.ratelimit_tracker.has_backoff(&scored.tier),
                })
            })
            .collect(),
    )
}

/// `GET /v1/routing/state` handler.
pub async fn routing_state_handler(State(state): State<AppState>) -> impl IntoResponse {
    let policy = state.policy_snapshot();
    let dt = Utc::now();
    Json(
        state
            .routing_telemetry
            .snapshot_json(&state, &policy.config, dt),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::QuotaSnapshot;
    use chrono::TimeZone;

    fn scored(tier: &str) -> ScoredTier {
        ScoredTier {
            tier: tier.to_string(),
            eligible: true,
            gate_reason: None,
            base_weight: 1.0,
            window_cost_multiplier: 1.0,
            effective_unit_cost: 1.0,
            headroom_factor: 1.0,
            urgency_factor: 1.0,
            burn_rate_factor: 1.0,
            sticky_bonus: 0.0,
            composite_score: 1.0,
            effective_rank: Some(1),
        }
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 22, 12, 0, 0).unwrap()
    }

    fn config_with_stale_after(stale_after_ms: u64) -> Config {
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
                "quotaSources": {
                    "minimax_plan": {
                        "kind": "file_snapshot",
                        "snapshotFile": "/tmp/minimax-quota.json",
                        "pollIntervalMs": 1,
                        "staleAfterMs": stale_after_ms
                    }
                },
                "dynamicOrder": {
                    "enabled": true,
                    "tiers": [
                        {"route": "zai,glm-5.4", "baseCost": 0.5},
                        {"route": "minimax,MiniMax-M4", "quotaSource": "minimax_plan"}
                    ]
                }
            }
        });
        std::fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();
        Config::from_file(path.to_str().unwrap()).expect("valid test config")
    }

    fn test_config() -> Config {
        config_with_stale_after(60_000)
    }

    #[test]
    fn ring_buffer_is_bounded_and_newest_first() {
        let telemetry = RoutingTelemetry::new();
        for idx in 0..(MAX_RECENT_DECISIONS + 25) {
            telemetry.record_decision(
                &format!("req-{idx}"),
                "claude-sonnet-4-6",
                10,
                None,
                0.0,
                vec![scored("zai,glm-5.4")],
                false,
                now(),
            );
        }
        let recent = telemetry.recent_decisions();
        assert_eq!(recent.len(), MAX_RECENT_DECISIONS);
        assert_eq!(
            recent[0].req_id,
            format!("req-{}", MAX_RECENT_DECISIONS + 24)
        );
        assert_eq!(recent.last().unwrap().req_id, "req-25");
    }

    #[test]
    fn decision_counters_track_first_reorder_and_sticky_affinity() {
        let telemetry = RoutingTelemetry::new();
        telemetry.record_decision(
            "req-1",
            "claude-sonnet-4-6",
            10,
            Some("zai,glm-5.4"),
            0.2,
            vec![scored("zai,glm-5.4")],
            true,
            now(),
        );
        let counters = telemetry.counters_snapshot();
        let tier = &counters["zai,glm-5.4"];
        assert_eq!(tier.selected_first, 1);
        assert_eq!(tier.dynamic_reordered, 1);
        assert_eq!(tier.sticky_affinity_hit, 1);
    }

    #[test]
    fn outcome_updates_matching_decision_and_counters() {
        let telemetry = RoutingTelemetry::new();
        telemetry.record_decision(
            "req-1",
            "claude-sonnet-4-6",
            10,
            None,
            0.0,
            vec![scored("zai,glm-5.4")],
            false,
            now(),
        );
        telemetry.record_outcome("req-1", "minimax,MiniMax-M4", false);
        telemetry.record_gated_out("zai,glm-5.4");
        telemetry.record_admission_deferred("minimax,MiniMax-M4");
        let recent = telemetry.recent_decisions();
        assert_eq!(recent[0].outcome, "failure");
        assert_eq!(recent[0].served_tier.as_deref(), Some("minimax,MiniMax-M4"));
        let counters = telemetry.counters_snapshot();
        assert_eq!(counters["minimax,MiniMax-M4"].served_failure, 1);
        assert_eq!(counters["zai,glm-5.4"].gated_out, 1);
        assert_eq!(counters["minimax,MiniMax-M4"].admission_deferred, 1);
    }

    #[test]
    fn snapshot_json_exposes_contract_keys_and_scores_every_tier() {
        let config = test_config();
        let state = AppState::from_config(config).unwrap();
        state
            .quota_tracker
            .update("minimax_plan", QuotaSnapshot::new(Some(80.0), Some(60.0)));
        let json =
            state
                .routing_telemetry
                .snapshot_json(&state, &state.policy_snapshot().config, now());
        for key in [
            "utc_now",
            "utc_weekday",
            "utc_hour",
            "build_sha",
            "config_schema_version",
            "policy_sha256",
            "quota_sources",
            "live_tier_scores",
            "counters",
            "recent_decisions",
        ] {
            assert!(json.get(key).is_some(), "missing key {key}");
        }
        assert_eq!(json["utc_weekday"], "tue");
        assert_eq!(json["utc_hour"], 12);
        let scores = json["live_tier_scores"].as_array().unwrap();
        assert_eq!(scores.len(), 2);
        assert_eq!(scores[0]["tier"], "zai,glm-5.4");
        assert_eq!(scores[0]["effective_rank"], 1);
        assert_eq!(scores[1]["effective_rank"], 2);
        for score in scores {
            for key in [
                "tier",
                "eligible",
                "gate_reason",
                "base_weight",
                "window_cost_multiplier",
                "effective_unit_cost",
                "headroom_factor",
                "urgency_factor",
                "burn_rate_factor",
                "composite_score",
                "effective_rank",
                "admission_inflight",
                "admission_limit",
                "rate_limited",
            ] {
                assert!(score.get(key).is_some(), "missing score key {key}");
            }
        }
        let source = &json["quota_sources"]["minimax_plan"];
        assert_eq!(source["fresh"], true);
        assert_eq!(source["interval_remaining_pct"], 80.0);
        assert_eq!(source["weekly_remaining_pct"], 60.0);
        assert_eq!(source["sample_count"], 1);
    }

    #[test]
    fn snapshot_json_reports_stale_quota_source() {
        let config = config_with_stale_after(1);
        let state = AppState::from_config(config).unwrap();
        state
            .quota_tracker
            .update("minimax_plan", QuotaSnapshot::new(Some(50.0), Some(50.0)));
        std::thread::sleep(Duration::from_millis(10));
        let json =
            state
                .routing_telemetry
                .snapshot_json(&state, &state.policy_snapshot().config, now());
        assert_eq!(json["quota_sources"]["minimax_plan"]["fresh"], false);
    }
}
