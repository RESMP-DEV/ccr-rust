// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;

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
