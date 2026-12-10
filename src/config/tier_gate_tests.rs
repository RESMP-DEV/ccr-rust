//! Validation and parsing tests for dynamic `Router.tierGates` configuration
//! and UTC `windowOverrides`.

use super::*;

fn load_config_from_router(router: serde_json::Value) -> Result<Config> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let payload = serde_json::json!({
        "Providers": [
            {
                "name": "zai",
                "api_base_url": "https://api.z.ai/v1",
                "api_key": "zai-key",
                "models": ["glm-5.4"]
            },
            {
                "name": "minimax",
                "api_base_url": "https://api.minimax.io/v1",
                "api_key": "mm-key",
                "models": ["MiniMax-M4"]
            }
        ],
        "Router": router
    });
    std::fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();
    Config::from_file(path.to_str().unwrap())
}

fn router_with_gate(gate: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "default": "zai,glm-5.4",
        "tiers": ["zai,glm-5.4", "minimax,MiniMax-M4"],
        "quotaSources": {
            "minimax_plan": {
                "kind": "file_snapshot",
                "snapshotFile": "/tmp/minimax-quota.json"
            }
        },
        "tierGates": {
            "minimax,MiniMax-M4": gate
        }
    })
}

#[test]
fn dynamic_tier_gate_and_non_overlapping_utc_windows_pass() {
    let cfg = load_config_from_router(router_with_gate(serde_json::json!({
        "maxPromptTokens": 100_000,
        "maxPromptTokensAtFullQuota": 160_000,
        "quotaSource": "minimax_plan",
        "minIntervalRemainingPct": 35.0,
        "minWeeklyRemainingPct": 15.0,
        "promoteMinIntervalRemainingPct": 60.0,
        "promoteMinWeeklyRemainingPct": 30.0,
        "intervalResetTaperWindowMs": 5_400_000,
        "minIntervalRemainingPctAtReset": 10.0,
        "bypassOnDirect": false,
        "promoteToFront": true,
        "windowOverrides": [
            {
                "startHourUtc": 15,
                "endHourUtc": 1,
                "minIntervalRemainingPct": 10.0,
                "minIntervalRemainingPctAtReset": 5.0,
                "promoteToFront": false
            },
            {
                "startHourUtc": 1,
                "endHourUtc": 15,
                "maxPromptTokensAtFullQuota": 140_000
            }
        ]
    })))
    .expect("valid dynamic tier gate config must load");

    let gate = &cfg.router().tier_gates["minimax,MiniMax-M4"];
    assert_eq!(gate.max_prompt_tokens_at_full_quota, Some(160_000));
    assert_eq!(gate.promote_min_interval_remaining_pct, Some(60.0));
    assert_eq!(gate.window_overrides.len(), 2);

    let offpeak = gate.effective_at_utc_hour(20);
    assert_eq!(offpeak.min_interval_remaining_pct, Some(10.0));
    assert_eq!(offpeak.min_interval_remaining_pct_at_reset, Some(5.0));
    assert!(!offpeak.promote_to_front);
    assert!(!offpeak.bypass_on_direct);

    let peak = gate.effective_at_utc_hour(10);
    assert_eq!(peak.min_interval_remaining_pct, Some(35.0));
    assert_eq!(peak.max_prompt_tokens_at_full_quota, Some(140_000));
    assert!(peak.promote_to_front);
    assert!(!peak.bypass_on_direct);
}

#[test]
fn window_override_matches_utc_hour_handles_wrapping_and_linear_ranges() {
    let linear = TierGateWindowOverride {
        start_hour_utc: 1,
        end_hour_utc: 15,
        ..Default::default()
    };
    assert!(!linear.matches_utc_hour(0));
    assert!(linear.matches_utc_hour(1));
    assert!(linear.matches_utc_hour(14));
    assert!(!linear.matches_utc_hour(15));

    let wrapping = TierGateWindowOverride {
        start_hour_utc: 15,
        end_hour_utc: 1,
        ..Default::default()
    };
    assert!(wrapping.matches_utc_hour(15));
    assert!(wrapping.matches_utc_hour(23));
    assert!(wrapping.matches_utc_hour(0));
    assert!(!wrapping.matches_utc_hour(1));
    assert!(!wrapping.matches_utc_hour(14));
}

#[test]
fn dynamic_tier_gate_rejects_overlapping_and_invalid_utc_windows() {
    let overlapping = load_config_from_router(router_with_gate(serde_json::json!({
        "quotaSource": "minimax_plan",
        "windowOverrides": [
            {"startHourUtc": 15, "endHourUtc": 1, "minIntervalRemainingPct": 10.0},
            {"startHourUtc": 22, "endHourUtc": 4, "minIntervalRemainingPct": 20.0}
        ]
    })))
    .unwrap_err();
    assert!(
        overlapping.to_string().contains("overlap at UTC hour"),
        "unexpected error: {overlapping}"
    );

    let bad_hour = load_config_from_router(router_with_gate(serde_json::json!({
        "windowOverrides": [
            {"startHourUtc": 24, "endHourUtc": 1}
        ]
    })))
    .unwrap_err();
    assert!(bad_hour.to_string().contains("must be < 24"), "{bad_hour}");

    let equal_hours = load_config_from_router(router_with_gate(serde_json::json!({
        "windowOverrides": [
            {"startHourUtc": 12, "endHourUtc": 12}
        ]
    })))
    .unwrap_err();
    assert!(
        equal_hours.to_string().contains("must differ"),
        "{equal_hours}"
    );
}

#[test]
fn dynamic_tier_gate_rejects_invalid_percentages_and_cross_field_bounds() {
    for bad_pct_gate in [
        serde_json::json!({"quotaSource": "minimax_plan", "promoteMinIntervalRemainingPct": 100.5}),
        serde_json::json!({"quotaSource": "minimax_plan", "promoteMinWeeklyRemainingPct": -1.0}),
        serde_json::json!({
            "quotaSource": "minimax_plan",
            "intervalResetTaperWindowMs": 1000,
            "minIntervalRemainingPctAtReset": 101.0
        }),
        serde_json::json!({
            "quotaSource": "minimax_plan",
            "windowOverrides": [{"startHourUtc": 1, "endHourUtc": 5, "minIntervalRemainingPct": -0.5}]
        }),
    ] {
        assert!(
            load_config_from_router(router_with_gate(bad_pct_gate)).is_err(),
            "out-of-range percentage must be rejected"
        );
    }

    // maxPromptTokensAtFullQuota < maxPromptTokens (base and override)
    let full_lt_base = load_config_from_router(router_with_gate(serde_json::json!({
        "quotaSource": "minimax_plan",
        "maxPromptTokens": 120_000,
        "maxPromptTokensAtFullQuota": 100_000
    })))
    .unwrap_err();
    assert!(
        full_lt_base
            .to_string()
            .contains("maxPromptTokensAtFullQuota (100000) must be >= maxPromptTokens (120000)"),
        "{full_lt_base}"
    );

    let override_full_lt_base = load_config_from_router(router_with_gate(serde_json::json!({
        "quotaSource": "minimax_plan",
        "maxPromptTokens": 100_000,
        "maxPromptTokensAtFullQuota": 160_000,
        "windowOverrides": [
            {"startHourUtc": 2, "endHourUtc": 6, "maxPromptTokens": 200_000}
        ]
    })))
    .unwrap_err();
    assert!(
        override_full_lt_base
            .to_string()
            .contains("maxPromptTokensAtFullQuota (160000) must be >= maxPromptTokens (200000)"),
        "{override_full_lt_base}"
    );

    // minIntervalRemainingPctAtReset > minIntervalRemainingPct (base and override)
    let reset_gt_min = load_config_from_router(router_with_gate(serde_json::json!({
        "quotaSource": "minimax_plan",
        "minIntervalRemainingPct": 30.0,
        "intervalResetTaperWindowMs": 60_000,
        "minIntervalRemainingPctAtReset": 35.0
    })))
    .unwrap_err();
    assert!(
        reset_gt_min.to_string().contains(
            "minIntervalRemainingPctAtReset (35) must be <= minIntervalRemainingPct (30)"
        ),
        "{reset_gt_min}"
    );

    let override_reset_gt_min = load_config_from_router(router_with_gate(serde_json::json!({
        "quotaSource": "minimax_plan",
        "minIntervalRemainingPct": 50.0,
        "intervalResetTaperWindowMs": 60_000,
        "minIntervalRemainingPctAtReset": 25.0,
        "windowOverrides": [
            {"startHourUtc": 15, "endHourUtc": 1, "minIntervalRemainingPct": 10.0}
        ]
    })))
    .unwrap_err();
    assert!(
        override_reset_gt_min.to_string().contains(
            "minIntervalRemainingPctAtReset (25) must be <= minIntervalRemainingPct (10)"
        ),
        "{override_reset_gt_min}"
    );

    // Missing prerequisites: quotaSource / taper window / maxPromptTokens / dead taper floors
    for missing_prereq in [
        serde_json::json!({"maxPromptTokens": 100_000, "maxPromptTokensAtFullQuota": 160_000}),
        serde_json::json!({"quotaSource": "minimax_plan", "maxPromptTokensAtFullQuota": 160_000}),
        serde_json::json!({"promoteMinIntervalRemainingPct": 60.0}),
        serde_json::json!({"intervalResetTaperWindowMs": 60_000}),
        serde_json::json!({"quotaSource": "minimax_plan", "intervalResetTaperWindowMs": 0}),
        serde_json::json!({"quotaSource": "minimax_plan", "minIntervalRemainingPctAtReset": 5.0}),
        serde_json::json!({
            "quotaSource": "minimax_plan",
            "intervalResetTaperWindowMs": 60_000
        }),
        serde_json::json!({
            "quotaSource": "minimax_plan",
            "intervalResetTaperWindowMs": 60_000,
            "minIntervalRemainingPctAtReset": 5.0
        }),
    ] {
        assert!(
            load_config_from_router(router_with_gate(missing_prereq)).is_err(),
            "missing prerequisite must be rejected"
        );
    }

    // minIntervalRemainingPctAtReset > promoteMinIntervalRemainingPct (with no minIntervalRemainingPct)
    let reset_gt_promo = load_config_from_router(router_with_gate(serde_json::json!({
        "quotaSource": "minimax_plan",
        "promoteMinIntervalRemainingPct": 60.0,
        "intervalResetTaperWindowMs": 60_000,
        "minIntervalRemainingPctAtReset": 90.0
    })))
    .unwrap_err();
    assert!(
        reset_gt_promo.to_string().contains(
            "minIntervalRemainingPctAtReset (90) must be <= promoteMinIntervalRemainingPct (60)"
        ),
        "{reset_gt_promo}"
    );
}
