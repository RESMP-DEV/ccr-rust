// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::config::TierGateWindowOverride;

fn plugins(value: serde_json::Value) -> PluginsConfig {
    serde_json::from_value(value).unwrap()
}

#[test]
fn fail_mode_request_plugins_are_detected() {
    let config = plugins(serde_json::json!({
        "plugins": {
            "redact": {"command": "/bin/cat", "on_error": "fail"},
            "shape": {"command": "/bin/cat", "on_error": "fail", "stages": "response"},
            "optional": {"command": "/bin/cat"}
        }
    }));
    let mut names = fail_mode_request_plugins(&config);
    names.sort();
    assert_eq!(names, vec!["redact".to_string()]);
}

fn config_file(router: serde_json::Value) -> ConfigFile {
    serde_json::from_value(serde_json::json!({
        "Providers": [],
        "Router": router
    }))
    .expect("parse ConfigFile")
}

#[test]
fn quota_and_tier_gates_valid_config_passes() {
    let cfg = config_file(serde_json::json!({
        "default": "minimax,MiniMax-M4",
        "quotaSources": {
            "minimax_plan": {
                "kind": "minimax_remains_percent",
                "url": "https://platform.minimax.io/backend/account/token_plan/remains_percent",
                "apiKey": "literal-test-key",
                "pollIntervalMs": 60000,
                "staleAfterMs": 300000,
                "requestTimeoutMs": 5000
            },
            "local_snap": {
                "kind": "file_snapshot",
                "snapshotFile": "~/.cache/quota.json"
            }
        },
        "tierGates": {
            "minimax,MiniMax-M4": {
                "maxPromptTokens": 24000,
                "quotaSource": "minimax_plan",
                "minIntervalRemainingPct": 50.0,
                "minWeeklyRemainingPct": 10.0,
                "bypassOnDirect": true,
                "bypassOnStrict": true,
                "promoteToFront": false
            }
        }
    }));
    validate_quota_and_tier_gates_with_override(&cfg, false).unwrap();
}

#[test]
fn request_deadline_clearing_the_tier_budget_passes() {
    let cfg = config_file(serde_json::json!({
        "default": "p,m",
        "requestDeadlineMs": 1_800_000,
        "tierRetries": {"m": {"streamFirstEventTimeoutMs": 600_000}}
    }));
    validate_request_deadline(&cfg.router, &cfg.providers).unwrap();
}

#[test]
fn request_deadline_below_the_tier_budget_is_rejected() {
    let cfg = config_file(serde_json::json!({
        "default": "p,m",
        "requestDeadlineMs": 100_000,
        "tierRetries": {"m": {"streamFirstEventTimeoutMs": 600_000}}
    }));
    let error = validate_request_deadline(&cfg.router, &cfg.providers).unwrap_err();
    assert!(
        error.to_string().contains("requestDeadlineMs"),
        "error should name the offending field: {error}"
    );
}

#[test]
fn request_deadline_below_default_tier_budget_is_rejected() {
    let cfg = config_file(serde_json::json!({
        "default": "p,m",
        "requestDeadlineMs": 60_000
    }));
    assert!(validate_request_deadline(&cfg.router, &cfg.providers).is_err());
}

#[test]
fn request_deadline_checks_routed_provider_defaults_not_unreferenced_providers() {
    // Routed provider `p` has no tierRetries entry (uses 120s default), so 60s fails.
    let routed_default: ConfigFile = serde_json::from_value(serde_json::json!({
        "Providers": [
            {"name": "p", "api_base_url": "http://127.0.0.1:1/v1", "api_key": "k", "models": ["m"]}
        ],
        "Router": {
            "default": "p,m",
            "requestDeadlineMs": 60_000,
            "tierRetries": {"other": {"streamFirstEventTimeoutMs": 30_000}}
        }
    }))
    .expect("parse ConfigFile");
    assert!(validate_request_deadline(&routed_default.router, &routed_default.providers).is_err());

    // Unreferenced provider `unused` must not force the 120s default when the routed tier sets 30s.
    let unreferenced: ConfigFile = serde_json::from_value(serde_json::json!({
        "Providers": [
            {"name": "fast", "api_base_url": "http://127.0.0.1:1/v1", "api_key": "k", "models": ["m"]},
            {"name": "unused", "api_base_url": "http://127.0.0.1:2/v1", "api_key": "k", "models": ["u"]}
        ],
        "Router": {
            "default": "fast,m",
            "requestDeadlineMs": 60_000,
            "tierRetries": {"fast": {"streamFirstEventTimeoutMs": 30_000}}
        }
    }))
    .expect("parse ConfigFile");
    validate_request_deadline(&unreferenced.router, &unreferenced.providers).unwrap();
}

#[test]
fn quota_source_allows_dollar_literal_and_rejects_unexpanded_braced_url() {
    let literal_dollar = config_file(serde_json::json!({
        "default": "p,m",
        "quotaSources": {
            "plan": {
                "kind": "minimax_remains_percent",
                "url": "https://example.test/quota",
                "apiKey": "pa$ssword"
            }
        }
    }));
    validate_quota_and_tier_gates_with_override(&literal_dollar, false).unwrap();

    let unexpanded_url = config_file(serde_json::json!({
        "default": "p,m",
        "quotaSources": {
            "plan": {
                "kind": "minimax_remains_percent",
                "url": "https://${QUOTA_HOST}/quota",
                "apiKey": "literal"
            }
        }
    }));
    let err = validate_quota_and_tier_gates_with_override(&unexpanded_url, false).unwrap_err();
    assert!(err.to_string().contains("url"));
}

#[test]
fn request_deadline_disabled_accepts_any_tier_budget() {
    let cfg = config_file(serde_json::json!({
        "default": "p,m",
        "requestDeadlineMs": 0,
        "tierRetries": {"m": {"streamFirstEventTimeoutMs": 600_000}}
    }));
    validate_request_deadline(&cfg.router, &cfg.providers).unwrap();
}

#[test]
fn quota_source_validation_rejects_invalid_fields() {
    let zero_poll = config_file(serde_json::json!({
        "default": "p,m",
        "quotaSources": {
            "q": {"kind": "file_snapshot", "snapshotFile": "/tmp/q.json", "pollIntervalMs": 0}
        }
    }));
    assert!(validate_quota_and_tier_gates_with_override(&zero_poll, false).is_err());

    let stale_lt_poll = config_file(serde_json::json!({
        "default": "p,m",
        "quotaSources": {
            "q": {
                "kind": "file_snapshot",
                "snapshotFile": "/tmp/q.json",
                "pollIntervalMs": 5000,
                "staleAfterMs": 4000
            }
        }
    }));
    assert!(validate_quota_and_tier_gates_with_override(&stale_lt_poll, false).is_err());

    let zero_timeout = config_file(serde_json::json!({
        "default": "p,m",
        "quotaSources": {
            "q": {"kind": "file_snapshot", "snapshotFile": "/tmp/q.json", "requestTimeoutMs": 0}
        }
    }));
    assert!(validate_quota_and_tier_gates_with_override(&zero_timeout, false).is_err());

    let missing_url = config_file(serde_json::json!({
        "default": "p,m",
        "quotaSources": {
            "q": {"kind": "minimax_remains_percent", "url": "   "}
        }
    }));
    assert!(validate_quota_and_tier_gates_with_override(&missing_url, false).is_err());

    let missing_file = config_file(serde_json::json!({
        "default": "p,m",
        "quotaSources": {
            "q": {"kind": "file_snapshot"}
        }
    }));
    assert!(validate_quota_and_tier_gates_with_override(&missing_file, false).is_err());

    let unexpanded_key = config_file(serde_json::json!({
        "default": "p,m",
        "quotaSources": {
            "q": {
                "kind": "minimax_remains_percent",
                "url": "https://example.test/remains",
                "apiKey": "${UNSET_MINIMAX_KEY}"
            }
        }
    }));
    assert!(validate_quota_and_tier_gates_with_override(&unexpanded_key, false).is_err());
    assert!(validate_quota_and_tier_gates_with_override(&unexpanded_key, true).is_ok());

    for bad_quota in [
        serde_json::json!({"kind": "minimax_remains_percent", "url": "https://example.test", "apiKey": "${UNSET_KEY}"}),
        serde_json::json!({"kind": "minimax_remains_percent", "url": "${UNSET_URL}"}),
        serde_json::json!({"kind": "file_snapshot", "snapshotFile": "${UNSET_SNAPSHOT}"}),
    ] {
        let cfg = config_file(serde_json::json!({
            "default": "p,m",
            "quotaSources": { "q": bad_quota }
        }));
        assert!(validate_quota_and_tier_gates_with_override(&cfg, false).is_err());
    }
}

#[test]
fn tier_gate_validation_rejects_invalid_entries() {
    let no_comma = config_file(serde_json::json!({
        "default": "p,m",
        "tierGates": {"minimax": {"maxPromptTokens": 1000}}
    }));
    assert!(validate_quota_and_tier_gates_with_override(&no_comma, false).is_err());

    let zero_tokens = config_file(serde_json::json!({
        "default": "p,m",
        "tierGates": {"minimax,MiniMax-M4": {"maxPromptTokens": 0}}
    }));
    assert!(validate_quota_and_tier_gates_with_override(&zero_tokens, false).is_err());

    let unknown_source = config_file(serde_json::json!({
        "default": "p,m",
        "tierGates": {"minimax,MiniMax-M4": {"quotaSource": "missing"}}
    }));
    assert!(validate_quota_and_tier_gates_with_override(&unknown_source, false).is_err());

    let bad_pct_high = config_file(serde_json::json!({
        "default": "p,m",
        "tierGates": {"minimax,MiniMax-M4": {"minIntervalRemainingPct": 101.0}}
    }));
    assert!(validate_quota_and_tier_gates_with_override(&bad_pct_high, false).is_err());

    let bad_pct_neg = config_file(serde_json::json!({
        "default": "p,m",
        "tierGates": {"minimax,MiniMax-M4": {"minWeeklyRemainingPct": -0.1}}
    }));
    assert!(validate_quota_and_tier_gates_with_override(&bad_pct_neg, false).is_err());
}

#[test]
fn unknown_keys_are_rejected_with_full_dotted_paths() {
    let root: ConfigFile = serde_json::from_value(serde_json::json!({
        "Providers": [],
        "Router": {"default": "p,m"},
        "notARealKey": true
    }))
    .unwrap();
    assert!(validate_unknown_keys(&root)
        .unwrap_err()
        .to_string()
        .contains("ConfigFile.notARealKey"));

    let router = config_file(serde_json::json!({
        "default": "p,m",
        "forceNonStreaming": false,
        "typo": true
    }));
    assert!(validate_unknown_keys(&router)
        .unwrap_err()
        .to_string()
        .contains("Router.typo"));

    let tier_gate = config_file(serde_json::json!({
        "default": "p,m",
        "tierGates": {
            "zai,glm-5.4": {
                "maxPromptTokens": 1000,
                "foo": true,
                "windowOverrides": [
                    {"startHourUtc": 1, "endHourUtc": 4, "bar": true}
                ]
            }
        }
    }));
    let err = validate_unknown_keys(&tier_gate).unwrap_err().to_string();
    assert!(err.contains("Router.tierGates.zai,glm-5.4.foo"), "{err}");

    let window = config_file(serde_json::json!({
        "default": "p,m",
        "tierGates": {
            "zai,glm-5.4": {
                "windowOverrides": [
                    {"startHourUtc": 1, "endHourUtc": 4, "bar": true}
                ]
            }
        }
    }));
    assert!(validate_unknown_keys(&window)
        .unwrap_err()
        .to_string()
        .contains("Router.tierGates.zai,glm-5.4.windowOverrides[0].bar"));

    let sections = config_file(serde_json::json!({
        "default": "p,m",
        "quotaSources": {
            "plan": {"kind": "file_snapshot", "snapshotFile": "/tmp/q.json", "nope": 1}
        }
    }));
    assert!(validate_unknown_keys(&sections)
        .unwrap_err()
        .to_string()
        .contains("Router.quotaSources.plan.nope"));

    let sticky = config_file(serde_json::json!({
        "default": "p,m",
        "stickySessions": {"enabled": true, "ttlMs": 1000, "extra": 1}
    }));
    assert!(validate_unknown_keys(&sticky)
        .unwrap_err()
        .to_string()
        .contains("Router.stickySessions.extra"));

    let sweeps = config_file(serde_json::json!({
        "default": "p,m",
        "retrySweeps": {"enabled": true, "maxSweeps": 1, "extra": 1}
    }));
    assert!(validate_unknown_keys(&sweeps)
        .unwrap_err()
        .to_string()
        .contains("Router.retrySweeps.extra"));

    let dynamic = config_file(serde_json::json!({
        "default": "p,m",
        "dynamicOrder": {
            "enabled": true,
            "tiers": [{
                "route": "p,m",
                "costWindows": [{"allDay": true, "extra": 1}],
                "extra": 1
            }],
            "weights": {"costExponent": 1.0, "extra": 1},
            "extra": 1
        }
    }));
    let err = validate_unknown_keys(&dynamic).unwrap_err().to_string();
    assert!(err.contains("Router.dynamicOrder"), "{err}");

    let reasoning = config_file(serde_json::json!({
        "default": "p,m",
        "tierGates": {
            "zai,glm-5.4": {
                "reasoningPolicy": {"defaultEffort": "low", "extra": 1}
            }
        }
    }));
    assert!(validate_unknown_keys(&reasoning)
        .unwrap_err()
        .to_string()
        .contains("Router.tierGates.zai,glm-5.4.reasoningPolicy.extra"));
}

#[test]
fn days_of_week_validation_and_utc_datetime_matching() {
    use chrono::Weekday;

    let bad_day = config_file(serde_json::json!({
        "default": "p,m",
        "tierGates": {
            "zai,glm-5.4": {
                "windowOverrides": [
                    {"startHourUtc": 1, "endHourUtc": 4, "daysOfWeek": ["funday"]}
                ]
            }
        }
    }));
    let err = validate_quota_and_tier_gates_with_override(&bad_day, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("daysOfWeek"), "{err}");

    let good = config_file(serde_json::json!({
        "default": "p,m",
        "tierGates": {
            "zai,glm-5.4": {
                "windowOverrides": [
                    {
                        "startHourUtc": 1,
                        "endHourUtc": 4,
                        "daysOfWeek": ["SAT", "sun"],
                        "minIntervalRemainingPct": 10.0
                    }
                ]
            }
        }
    }));
    validate_quota_and_tier_gates_with_override(&good, false).unwrap();

    let weekend = TierGateWindowOverride {
        start_hour_utc: 1,
        end_hour_utc: 4,
        days_of_week: Some(vec!["sat".to_string(), "sun".to_string()]),
        ..Default::default()
    };
    assert!(weekend.matches_utc_datetime(Weekday::Sat, 1));
    assert!(weekend.matches_utc_datetime(Weekday::Sun, 3));
    assert!(!weekend.matches_utc_datetime(Weekday::Sat, 4));
    assert!(!weekend.matches_utc_datetime(Weekday::Fri, 2));

    let fri_to_mon = TierGateWindowOverride {
        start_hour_utc: 10,
        end_hour_utc: 1,
        days_of_week: Some(vec![
            "fri".to_string(),
            "sat".to_string(),
            "sun".to_string(),
        ]),
        ..Default::default()
    };
    assert!(fri_to_mon.matches_utc_datetime(Weekday::Fri, 10));
    assert!(fri_to_mon.matches_utc_datetime(Weekday::Sat, 0));
    assert!(fri_to_mon.matches_utc_datetime(Weekday::Sun, 23));
    assert!(fri_to_mon.matches_utc_datetime(Weekday::Mon, 0));
    assert!(!fri_to_mon.matches_utc_datetime(Weekday::Mon, 1));
    assert!(!fri_to_mon.matches_utc_datetime(Weekday::Wed, 12));
}

#[test]
fn dynamic_order_rejects_invalid_routes_quota_references_and_numbers() {
    let bad_route = config_file(serde_json::json!({
        "default": "p,m",
        "dynamicOrder": {
            "enabled": true,
            "tiers": [{"route": "no-comma"}]
        }
    }));
    let err = validate_unknown_keys(&bad_route).unwrap_err().to_string();
    assert!(err.contains("Router.dynamicOrder.tiers[0].route"), "{err}");

    let bad_source = config_file(serde_json::json!({
        "default": "p,m",
        "quotaSources": {
            "known": {"kind": "file_snapshot", "snapshotFile": "/tmp/q.json"}
        },
        "dynamicOrder": {
            "tiers": [{"route": "p,m", "quotaSource": "missing"}]
        }
    }));
    let err = validate_unknown_keys(&bad_source).unwrap_err().to_string();
    assert!(
        err.contains("Router.dynamicOrder.tiers[0].quotaSource must reference"),
        "{err}"
    );

    for (field, value, expected) in [
        ("baseWeight", serde_json::json!(0.0), "baseWeight"),
        ("baseCost", serde_json::json!(-1.0), "baseCost"),
        (
            "cacheReadDiscount",
            serde_json::json!(0.96),
            "cacheReadDiscount",
        ),
        (
            "targetUrgencyPctPerHour",
            serde_json::json!(-1.0),
            "targetUrgencyPctPerHour",
        ),
    ] {
        let mut tier = serde_json::json!({"route": "p,m"});
        tier[field] = value;
        let bad = config_file(serde_json::json!({
            "default": "p,m",
            "dynamicOrder": {"tiers": [tier]}
        }));
        let err = validate_unknown_keys(&bad).unwrap_err().to_string();
        assert!(
            err.contains(&format!("Router.dynamicOrder.tiers[0].{expected}")),
            "{err}"
        );
    }

    let bad_weight = config_file(serde_json::json!({
        "default": "p,m",
        "dynamicOrder": {"weights": {"maxBurnRatePctPerHour": 0.0}}
    }));
    let err = validate_unknown_keys(&bad_weight).unwrap_err().to_string();
    assert!(
        err.contains("Router.dynamicOrder.weights.maxBurnRatePctPerHour"),
        "{err}"
    );

    let valid = config_file(serde_json::json!({
        "default": "p,m",
        "quotaSources": {
            "known": {"kind": "file_snapshot", "snapshotFile": "/tmp/q.json"}
        },
        "dynamicOrder": {
            "enabled": true,
            "tiers": [{
                "route": "p,m",
                "quotaSource": "known",
                "baseWeight": 1.5,
                "baseCost": 0.5,
                "cacheReadDiscount": 0.9,
                "targetUrgencyPctPerHour": 12.0
            }],
            "weights": {
                "costExponent": 0.75,
                "headroomWeight": 1.0,
                "weeklyScarcityPower": 1.2,
                "urgencyBoostWeight": 0.5,
                "targetUrgencyPctPerHour": 20.0,
                "burnRatePenaltyWeight": 0.5,
                "maxBurnRatePctPerHour": 50.0,
                "stickyBonusMax": 0.35,
                "stickyFullTokens": 150000.0
            }
        }
    }));
    validate_unknown_keys(&valid).unwrap();
}

#[test]
fn dynamic_cost_window_requires_rfc3339_timestamps_and_ordered_range() {
    let invalid = config_file(serde_json::json!({
        "default": "p,m",
        "dynamicOrder": {
            "tiers": [{
                "route": "p,m",
                "costWindows": [{
                    "allDay": true,
                    "effectiveFromUtc": "yesterday",
                    "effectiveUntilUtc": "2026-12-22T00:00:00Z"
                }]
            }]
        }
    }));
    let err = validate_unknown_keys(&invalid).unwrap_err().to_string();
    assert!(
        err.contains(
            "Router.dynamicOrder.tiers[0].costWindows[0].effectiveFromUtc must be an RFC-3339"
        ),
        "{err}"
    );

    let equal_range = config_file(serde_json::json!({
        "default": "p,m",
        "dynamicOrder": {
            "tiers": [{
                "route": "p,m",
                "costWindows": [{
                    "allDay": true,
                    "effectiveFromUtc": "2026-12-22T00:00:00Z",
                    "effectiveUntilUtc": "2026-12-22T00:00:00Z"
                }]
            }]
        }
    }));
    let err = validate_unknown_keys(&equal_range).unwrap_err().to_string();
    assert!(
        err.contains("effectiveFromUtc must be < effectiveUntilUtc"),
        "{err}"
    );

    let valid = config_file(serde_json::json!({
        "default": "p,m",
        "dynamicOrder": {
            "enabled": true,
            "tiers": [{
                "route": "p,m",
                "costWindows": [{
                    "allDay": true,
                    "effectiveFromUtc": "2026-12-22T00:00:00Z",
                    "effectiveUntilUtc": "2026-12-23T00:00:00Z",
                    "multiplier": 0.5
                }]
            }]
        }
    }));
    validate_unknown_keys(&valid).unwrap();
}

#[test]
fn dynamic_cost_window_rejects_bad_hours_and_weekdays() {
    for (window, expected) in [
        (
            serde_json::json!({"startHourUtc": 24, "endHourUtc": 1}),
            "startHourUtc must be in 0..=23",
        ),
        (
            serde_json::json!({"startHourUtc": 1, "endHourUtc": 24}),
            "endHourUtc 24 (full day) requires startHourUtc 0",
        ),
        (
            serde_json::json!({"startHourUtc": 5, "endHourUtc": 5}),
            "matches nothing; set allDay: true",
        ),
        (
            serde_json::json!({"allDay": true, "daysOfWeek": ["funday"]}),
            "daysOfWeek entries must be case-insensitive `mon`..`sun`",
        ),
        (
            serde_json::json!({"allDay": true, "multiplier": 0.0}),
            "multiplier must be a finite number > 0",
        ),
        (
            serde_json::json!({"allDay": true, "baseCostOverride": -2.0}),
            "baseCostOverride must be a finite number > 0",
        ),
    ] {
        let bad = config_file(serde_json::json!({
            "default": "p,m",
            "dynamicOrder": {
                "tiers": [{"route": "p,m", "costWindows": [window]}]
            }
        }));
        let err = validate_unknown_keys(&bad).unwrap_err().to_string();
        assert!(err.contains(expected), "{err}");
    }

    let all_day = config_file(serde_json::json!({
        "default": "p,m",
        "dynamicOrder": {
            "tiers": [{
                "route": "p,m",
                "costWindows": [{"allDay": true, "daysOfWeek": ["sat", "SUN"]}]
            }]
        }
    }));
    validate_unknown_keys(&all_day).unwrap();
}
