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

#[test]
fn workload_gate_fields_resolve_across_window_overrides_and_validate_bounds() {
    let cfg = load_config_from_router(router_with_gate(serde_json::json!({
        "minPromptTokens": 500,
        "maxPromptTokens": 10_000,
        "maxMessageCount": 12,
        "excludeToolContinuations": true,
        "requireThinking": false,
        "excludeImages": true,
        "windowOverrides": [
            {
                "startHourUtc": 15,
                "endHourUtc": 1,
                "minPromptTokens": 100,
                "maxMessageCount": 24,
                "excludeToolContinuations": false,
                "requireThinking": true,
                "excludeImages": false
            }
        ]
    })))
    .expect("valid workload gate config must load");

    let gate = &cfg.router().tier_gates["minimax,MiniMax-M4"];
    let peak = gate.effective_at_utc_hour(10);
    assert_eq!(peak.min_prompt_tokens, Some(500));
    assert_eq!(peak.max_message_count, Some(12));
    assert!(peak.exclude_tool_continuations);
    assert!(!peak.require_thinking);
    assert!(peak.exclude_images);

    let offpeak = gate.effective_at_utc_hour(20);
    assert_eq!(offpeak.min_prompt_tokens, Some(100));
    assert_eq!(offpeak.max_message_count, Some(24));
    assert!(!offpeak.exclude_tool_continuations);
    assert!(offpeak.require_thinking);
    assert!(!offpeak.exclude_images);

    // Reject maxMessageCount: 0 (base and override)
    let base_zero_msgs = load_config_from_router(router_with_gate(serde_json::json!({
        "maxMessageCount": 0
    })))
    .unwrap_err();
    assert!(
        base_zero_msgs
            .to_string()
            .contains("maxMessageCount must be > 0"),
        "{base_zero_msgs}"
    );

    let override_zero_msgs = load_config_from_router(router_with_gate(serde_json::json!({
        "maxMessageCount": 5,
        "windowOverrides": [
            {"startHourUtc": 2, "endHourUtc": 6, "maxMessageCount": 0}
        ]
    })))
    .unwrap_err();
    assert!(
        override_zero_msgs
            .to_string()
            .contains("maxMessageCount must be > 0"),
        "{override_zero_msgs}"
    );

    // Reject minPromptTokens > maxPromptTokens (base and override)
    let base_min_gt_max = load_config_from_router(router_with_gate(serde_json::json!({
        "minPromptTokens": 20_000,
        "maxPromptTokens": 10_000
    })))
    .unwrap_err();
    assert!(
        base_min_gt_max
            .to_string()
            .contains("minPromptTokens (20000) must be <= maxPromptTokens (10000)"),
        "{base_min_gt_max}"
    );

    let override_min_gt_max = load_config_from_router(router_with_gate(serde_json::json!({
        "minPromptTokens": 1_000,
        "maxPromptTokens": 10_000,
        "windowOverrides": [
            {"startHourUtc": 2, "endHourUtc": 6, "minPromptTokens": 15_000}
        ]
    })))
    .unwrap_err();
    assert!(
        override_min_gt_max
            .to_string()
            .contains("minPromptTokens (15000) must be <= maxPromptTokens (10000)"),
        "{override_min_gt_max}"
    );

    let override_max_lt_base_min = load_config_from_router(router_with_gate(serde_json::json!({
        "minPromptTokens": 5_000,
        "maxPromptTokens": 10_000,
        "windowOverrides": [
            {"startHourUtc": 2, "endHourUtc": 6, "maxPromptTokens": 4_000}
        ]
    })))
    .unwrap_err();
    assert!(
        override_max_lt_base_min
            .to_string()
            .contains("minPromptTokens (5000) must be <= maxPromptTokens (4000)"),
        "{override_max_lt_base_min}"
    );

    // Accept minPromptTokens inside (base maxPromptTokens, maxPromptTokensAtFullQuota]
    let full_quota_band = load_config_from_router(router_with_gate(serde_json::json!({
        "quotaSource": "minimax_plan",
        "maxPromptTokens": 50_000,
        "maxPromptTokensAtFullQuota": 160_000,
        "minPromptTokens": 100_000
    })))
    .expect("minPromptTokens between base and full-quota ceiling must be accepted");
    assert_eq!(
        full_quota_band.router().tier_gates["minimax,MiniMax-M4"].min_prompt_tokens,
        Some(100_000)
    );

    // Reject minPromptTokens > maxPromptTokensAtFullQuota
    let min_gt_full = load_config_from_router(router_with_gate(serde_json::json!({
        "quotaSource": "minimax_plan",
        "maxPromptTokens": 50_000,
        "maxPromptTokensAtFullQuota": 160_000,
        "minPromptTokens": 200_000
    })))
    .unwrap_err();
    assert!(
        min_gt_full
            .to_string()
            .contains("minPromptTokens (200000) must be <= maxPromptTokensAtFullQuota (160000)"),
        "{min_gt_full}"
    );
}

#[test]
fn workload_gate_fields_deserialize_from_snake_case_aliases() {
    let cfg = load_config_from_router(router_with_gate(serde_json::json!({
        "min_prompt_tokens": 1_200,
        "max_message_count": 6,
        "exclude_tool_continuations": true,
        "require_thinking": true,
        "exclude_images": true
    })))
    .expect("snake_case workload gate aliases must deserialize");

    let gate = &cfg.router().tier_gates["minimax,MiniMax-M4"];
    assert_eq!(gate.min_prompt_tokens, Some(1_200));
    assert_eq!(gate.max_message_count, Some(6));
    assert!(gate.exclude_tool_continuations);
    assert!(gate.require_thinking);
    assert!(gate.exclude_images);
}

#[test]
fn reasoning_policy_serde_overrides_and_validation_rules() {
    let cfg = load_config_from_router(router_with_gate(serde_json::json!({
        "quotaSource": "minimax_plan",
        "reasoningPolicy": {
            "defaultEffort": "medium",
            "maxEffort": "xhigh",
            "toolContinuationMaxEffort": "low",
            "largePromptTokens": 40_000,
            "largePromptMaxEffort": "low",
            "quotaLowIntervalPct": 25.0,
            "quotaLowMaxEffort": "minimal",
            "retryStepDown": 1,
            "hedgeMaxEffort": "low",
            "highConcurrencyThreshold": 8,
            "highConcurrencyMaxEffort": "medium",
            "maxThinkingBudgetTokens": 4096,
            "bypassOnStrict": false
        },
        "windowOverrides": [
            {
                "startHourUtc": 15,
                "endHourUtc": 1,
                "reasoningPolicy": {
                    "maxEffort": "max",
                    "compactionMaxEffort": "medium"
                }
            }
        ]
    })))
    .expect("valid reasoningPolicy config must load");

    let gate = &cfg.router().tier_gates["minimax,MiniMax-M4"];
    let peak = gate.effective_at_utc_hour(10);
    let peak_rp = peak.reasoning_policy.expect("base reasoningPolicy");
    assert_eq!(peak_rp.default_effort, Some(ReasoningEffort::Medium));
    assert_eq!(peak_rp.max_effort, Some(ReasoningEffort::Max));
    assert_eq!(peak_rp.compaction_max_effort, Some(ReasoningEffort::Low));
    assert!(!peak_rp.bypass_on_strict);

    let offpeak = gate.effective_at_utc_hour(20);
    let offpeak_rp = offpeak.reasoning_policy.expect("override reasoningPolicy");
    assert_eq!(offpeak_rp.default_effort, Some(ReasoningEffort::Medium));
    assert_eq!(offpeak_rp.max_effort, Some(ReasoningEffort::Max));
    assert_eq!(
        offpeak_rp.compaction_max_effort,
        Some(ReasoningEffort::Medium)
    );
    assert_eq!(
        offpeak_rp.tool_continuation_max_effort,
        Some(ReasoningEffort::Low)
    );
    assert_eq!(offpeak_rp.max_thinking_budget_tokens, Some(4096));
    assert_eq!(offpeak_rp.retry_step_down, 1);
    assert!(!offpeak_rp.bypass_on_strict);
    assert_eq!(offpeak_rp.large_prompt_tokens, Some(40_000));
    assert_eq!(
        offpeak_rp.large_prompt_max_effort,
        Some(ReasoningEffort::Low)
    );
    assert_eq!(offpeak_rp.quota_low_interval_pct, Some(25.0));
    assert_eq!(
        offpeak_rp.quota_low_max_effort,
        Some(ReasoningEffort::Minimal)
    );
    assert_eq!(offpeak_rp.hedge_max_effort, Some(ReasoningEffort::Low));
    assert_eq!(offpeak_rp.high_concurrency_threshold, Some(8));
    assert_eq!(
        offpeak_rp.high_concurrency_max_effort,
        Some(ReasoningEffort::Medium)
    );

    for bad_policy in [
        serde_json::json!({
            "reasoningPolicy": {"defaultEffort": "high", "maxEffort": "low"}
        }),
        serde_json::json!({
            "reasoningPolicy": {"largePromptTokens": 10_000}
        }),
        serde_json::json!({
            "reasoningPolicy": {"largePromptMaxEffort": "low"}
        }),
        serde_json::json!({
            "reasoningPolicy": {"largePromptTokens": 0, "largePromptMaxEffort": "low"}
        }),
        serde_json::json!({
            "quotaSource": "minimax_plan",
            "reasoningPolicy": {"quotaLowIntervalPct": 20.0}
        }),
        serde_json::json!({
            "quotaSource": "minimax_plan",
            "reasoningPolicy": {"quotaLowMaxEffort": "low"}
        }),
        serde_json::json!({
            "quotaSource": "minimax_plan",
            "reasoningPolicy": {"quotaLowIntervalPct": 0.0, "quotaLowMaxEffort": "low"}
        }),
        serde_json::json!({
            "quotaSource": "minimax_plan",
            "reasoningPolicy": {"quotaLowIntervalPct": 100.5, "quotaLowMaxEffort": "low"}
        }),
        serde_json::json!({
            "reasoningPolicy": {"quotaLowIntervalPct": 25.0, "quotaLowMaxEffort": "low"}
        }),
        serde_json::json!({
            "reasoningPolicy": {"highConcurrencyThreshold": 4}
        }),
        serde_json::json!({
            "reasoningPolicy": {"highConcurrencyMaxEffort": "low"}
        }),
        serde_json::json!({
            "reasoningPolicy": {"highConcurrencyThreshold": 0, "highConcurrencyMaxEffort": "low"}
        }),
        serde_json::json!({
            "reasoningPolicy": {"retryStepDown": 6}
        }),
        serde_json::json!({
            "reasoningPolicy": {"maxThinkingBudgetTokens": 1023}
        }),
        serde_json::json!({
            "windowOverrides": [
                {
                    "startHourUtc": 2,
                    "endHourUtc": 6,
                    "reasoningPolicy": {"quotaLowIntervalPct": 15.0, "quotaLowMaxEffort": "low"}
                }
            ]
        }),
        // Cross-field override errors against base policy or missing base pair:
        serde_json::json!({
            "reasoningPolicy": {"maxEffort": "low"},
            "windowOverrides": [
                {
                    "startHourUtc": 2,
                    "endHourUtc": 6,
                    "reasoningPolicy": {"defaultEffort": "high"}
                }
            ]
        }),
        serde_json::json!({
            "reasoningPolicy": {"maxEffort": "medium"},
            "windowOverrides": [
                {
                    "startHourUtc": 2,
                    "endHourUtc": 6,
                    "reasoningPolicy": {"largePromptTokens": 20_000}
                }
            ]
        }),
    ] {
        assert!(
            load_config_from_router(router_with_gate(bad_policy.clone())).is_err(),
            "invalid reasoningPolicy must be rejected: {bad_policy}"
        );
    }
}

#[test]
fn compaction_max_effort_inherit_disables_cap_in_base_and_overrides() {
    // Omitted field keeps the Some(Low) default.
    let omitted = load_config_from_router(router_with_gate(serde_json::json!({
        "reasoningPolicy": {"maxEffort": "medium"}
    })))
    .unwrap();
    let gate = &omitted.router().tier_gates["minimax,MiniMax-M4"];
    let base = gate.effective_at_utc_hour(10);
    assert_eq!(
        base.reasoning_policy.unwrap().compaction_max_effort,
        Some(ReasoningEffort::Low)
    );

    for inherit in [serde_json::json!("inherit"), serde_json::json!(null)] {
        let cfg = load_config_from_router(router_with_gate(serde_json::json!({
            "reasoningPolicy": {
                "maxEffort": "medium",
                "compactionMaxEffort": inherit.clone()
            },
            // An override can raise the cap explicitly (15:00-01:00 UTC) ...
            "windowOverrides": [
                {
                    "startHourUtc": 15,
                    "endHourUtc": 1,
                    "reasoningPolicy": {"compactionMaxEffort": "high"}
                },
                // ... or clear a base cap with "inherit" / null (02:00-04:00).
                {
                    "startHourUtc": 2,
                    "endHourUtc": 4,
                    "reasoningPolicy": {"compactionMaxEffort": inherit.clone()}
                },
                // An omitted field in an override preserves the base value.
                {
                    "startHourUtc": 5,
                    "endHourUtc": 7,
                    "reasoningPolicy": {"maxEffort": "high"}
                }
            ]
        })))
        .unwrap_or_else(|e| panic!("inherit spelling {inherit} must load: {e}"));
        let gate = &cfg.router().tier_gates["minimax,MiniMax-M4"];

        let base = gate.effective_at_utc_hour(10).reasoning_policy.unwrap();
        assert_eq!(base.compaction_max_effort, None, "base {inherit}");
        assert_eq!(base.max_effort, Some(ReasoningEffort::Medium));

        let raised = gate.effective_at_utc_hour(16).reasoning_policy.unwrap();
        assert_eq!(raised.compaction_max_effort, Some(ReasoningEffort::High));

        let cleared = gate.effective_at_utc_hour(3).reasoning_policy.unwrap();
        assert_eq!(cleared.compaction_max_effort, None, "override {inherit}");

        let preserved = gate.effective_at_utc_hour(6).reasoning_policy.unwrap();
        // The base here is `inherit`, so an omitted override field preserves
        // the disabled cap rather than the neighbouring override's `high`.
        assert_eq!(
            preserved.compaction_max_effort, None,
            "omitted override field preserves the base cap"
        );
        assert_eq!(preserved.max_effort, Some(ReasoningEffort::High));
    }

    // Base Some(Low) cleared by an override, and `apply_over` directly.
    let cfg = load_config_from_router(router_with_gate(serde_json::json!({
        "reasoningPolicy": {"compactionMaxEffort": "low"},
        "windowOverrides": [
            {
                "startHourUtc": 15,
                "endHourUtc": 1,
                "reasoningPolicy": {"compactionMaxEffort": "inherit"}
            }
        ]
    })))
    .unwrap();
    let gate = &cfg.router().tier_gates["minimax,MiniMax-M4"];
    assert_eq!(
        gate.effective_at_utc_hour(10)
            .reasoning_policy
            .unwrap()
            .compaction_max_effort,
        Some(ReasoningEffort::Low)
    );
    assert_eq!(
        gate.effective_at_utc_hour(20)
            .reasoning_policy
            .unwrap()
            .compaction_max_effort,
        None
    );
    let base = ReasoningPolicyConfig::default();
    let unchanged = ReasoningPolicyOverride::default().apply_over(Some(&base));
    assert_eq!(unchanged.compaction_max_effort, Some(ReasoningEffort::Low));
    let cleared = ReasoningPolicyOverride {
        compaction_max_effort: Some(None),
        ..Default::default()
    }
    .apply_over(Some(&base));
    assert_eq!(cleared.compaction_max_effort, None);
    assert_eq!(
        cleared,
        ReasoningPolicyConfig {
            compaction_max_effort: None,
            ..ReasoningPolicyConfig::default()
        }
    );

    // A disabled cap round-trips as "inherit" rather than re-enabling Low.
    let policy = ReasoningPolicyConfig {
        compaction_max_effort: None,
        ..ReasoningPolicyConfig::default()
    };
    let wire = serde_json::to_value(&policy).unwrap();
    assert_eq!(wire["compactionMaxEffort"], "inherit");
    let back: ReasoningPolicyConfig = serde_json::from_value(wire).unwrap();
    assert_eq!(back.compaction_max_effort, None);
    assert_eq!(
        serde_json::to_value(ReasoningPolicyConfig::default()).unwrap()["compactionMaxEffort"],
        "low"
    );

    // Override round-trip: omitted stays None, Some(None) serializes as "inherit".
    let omitted_ov = ReasoningPolicyOverride::default();
    let omitted_wire = serde_json::to_value(&omitted_ov).unwrap();
    assert!(omitted_wire.get("compactionMaxEffort").is_none());
    let omitted_back: ReasoningPolicyOverride = serde_json::from_value(omitted_wire).unwrap();
    assert_eq!(omitted_back.compaction_max_effort, None);

    let inherit_ov = ReasoningPolicyOverride {
        compaction_max_effort: Some(None),
        ..Default::default()
    };
    let inherit_wire = serde_json::to_value(&inherit_ov).unwrap();
    assert_eq!(inherit_wire["compactionMaxEffort"], "inherit");
    let inherit_back: ReasoningPolicyOverride = serde_json::from_value(inherit_wire).unwrap();
    assert_eq!(inherit_back.compaction_max_effort, Some(None));

    // Unknown spellings are rejected rather than silently disabling the cap.
    assert!(load_config_from_router(router_with_gate(serde_json::json!({
        "reasoningPolicy": {"compactionMaxEffort": "inhert"}
    })))
    .is_err());
}

#[test]
fn promote_min_urgency_pct_per_hour_validates_and_overrides() {
    let valid = load_config_from_router(router_with_gate(serde_json::json!({
        "quotaSource": "minimax_plan",
        "promoteToFront": true,
        "promoteMinUrgencyPctPerHour": 25.0,
        "windowOverrides": [
            {
                "startHourUtc": 10,
                "endHourUtc": 14,
                "promoteMinUrgencyPctPerHour": 15.0
            }
        ]
    })))
    .expect("valid promoteMinUrgencyPctPerHour");
    let gate = &valid.router().tier_gates["minimax,MiniMax-M4"];
    assert_eq!(
        gate.effective_at_utc_hour(5)
            .promote_min_urgency_pct_per_hour,
        Some(25.0)
    );
    assert_eq!(
        gate.effective_at_utc_hour(12)
            .promote_min_urgency_pct_per_hour,
        Some(15.0)
    );

    // Reject negative urgency threshold.
    assert!(load_config_from_router(router_with_gate(serde_json::json!({
        "quotaSource": "minimax_plan",
        "promoteToFront": true,
        "promoteMinUrgencyPctPerHour": -1.0
    })))
    .is_err());

    // Reject missing quotaSource.
    assert!(load_config_from_router(router_with_gate(serde_json::json!({
        "promoteToFront": true,
        "promoteMinUrgencyPctPerHour": 25.0
    })))
    .is_err());

    // Reject negative urgency threshold inside windowOverrides.
    assert!(load_config_from_router(router_with_gate(serde_json::json!({
        "quotaSource": "minimax_plan",
        "windowOverrides": [
            {
                "startHourUtc": 10,
                "endHourUtc": 14,
                "promoteMinUrgencyPctPerHour": -0.5
            }
        ]
    })))
    .is_err());
}
