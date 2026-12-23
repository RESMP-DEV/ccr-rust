// SPDX-License-Identifier: AGPL-3.0-or-later

//! Compact `x-ccr-cache-economics` HTTP response header builder.
//!
//! Exposes the resolved provider's KV-cache pricing parameters (`alpha`, `beta`,
//! `effort_in_cache_key`) alongside live tier-gate headroom (`effective_max_prompt_tokens`,
//! `interval_remaining_pct`, `weekly_remaining_pct`) so cooperative clients
//! such as Codex can coordinate cache-preserving prompt and effort decisions.

use axum::{http::HeaderValue, response::Response};
use serde::{Deserialize, Serialize};

use super::selection::{effective_max_prompt_tokens, fresh_snapshot};
use crate::config::Config;
use crate::quota::QuotaTracker;
use chrono::{Datelike, Timelike};

pub(super) const X_CCR_CACHE_ECONOMICS_HEADER: &str = "x-ccr-cache-economics";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct CacheEconomicsHeader {
    pub tier: String,
    pub provider: String,
    pub alpha: f64,
    pub beta: f64,
    pub effort_in_cache_key: bool,
    pub effective_max_prompt_tokens: Option<u64>,
    pub interval_remaining_pct: Option<f64>,
    pub weekly_remaining_pct: Option<f64>,
}

pub(super) fn build_cache_economics_header(
    config: &Config,
    quota_tracker: &QuotaTracker,
    tier: &str,
) -> Option<HeaderValue> {
    let provider = config.resolve_provider(tier)?;
    let (default_alpha, default_beta, default_effort_in_cache_key) =
        provider.protocol.cache_economics_defaults();
    let alpha = provider.cache_read_discount.unwrap_or(default_alpha);
    let beta = provider.cache_write_multiplier.unwrap_or(default_beta);
    let effort_in_cache_key = provider
        .effort_in_cache_key
        .unwrap_or(default_effort_in_cache_key);

    let (effective_max_prompt_tokens, interval_remaining_pct, weekly_remaining_pct) =
        match config.router().tier_gates.get(tier) {
            Some(gate) => {
                let now = chrono::Utc::now();
                let eff = gate.effective_at_utc_datetime(
                    now.weekday(),
                    u8::try_from(now.hour()).unwrap_or(0),
                );
                let snap = fresh_snapshot(config, quota_tracker, eff.quota_source);
                let max_tokens = effective_max_prompt_tokens(&eff, snap.as_ref());
                let interval_pct = snap.as_ref().and_then(|s| s.interval_remaining_pct);
                let weekly_pct = snap.as_ref().and_then(|s| s.weekly_remaining_pct);
                (max_tokens, interval_pct, weekly_pct)
            }
            None => (None, None, None),
        };

    let payload = CacheEconomicsHeader {
        tier: tier.to_string(),
        provider: provider.name.clone(),
        alpha,
        beta,
        effort_in_cache_key,
        effective_max_prompt_tokens,
        interval_remaining_pct,
        weekly_remaining_pct,
    };

    let json = serde_json::to_string(&payload).ok()?;
    HeaderValue::from_str(&json).ok()
}

pub(super) fn attach_cache_economics_header(
    response: &mut Response,
    config: &Config,
    quota_tracker: &QuotaTracker,
    tier: &str,
) {
    if let Some(value) = build_cache_economics_header(config, quota_tracker, tier) {
        response
            .headers_mut()
            .insert(X_CCR_CACHE_ECONOMICS_HEADER, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::validate::validate_provider_contracts;
    use crate::config::Provider;
    use crate::quota::QuotaSnapshot;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use serde_json::json;

    fn load_config(payload: serde_json::Value) -> anyhow::Result<Config> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();
        Config::from_file(path.to_str().unwrap())
    }

    fn parse_header(value: HeaderValue) -> CacheEconomicsHeader {
        serde_json::from_str(value.to_str().unwrap()).unwrap()
    }

    #[test]
    fn protocol_defaults_match_empirical_baselines() {
        let config = load_config(json!({
            "Providers": [
                {
                    "name": "zai",
                    "api_base_url": "https://api.z.ai/v1",
                    "api_key": "zai-key",
                    "protocol": "responses",
                    "models": ["glm-5.4"]
                },
                {
                    "name": "minimax",
                    "api_base_url": "https://api.minimax.io/anthropic",
                    "api_key": "mm-key",
                    "protocol": "anthropic",
                    "models": ["MiniMax-M4"]
                },
                {
                    "name": "gemini",
                    "api_base_url": "https://generativelanguage.googleapis.com/v1beta/openai",
                    "api_key": "gem-key",
                    "protocol": "openai",
                    "models": ["gemini-3.1-pro"]
                }
            ],
            "Router": {
                "default": "zai,glm-5.4",
                "tiers": ["zai,glm-5.4", "minimax,MiniMax-M4", "gemini,gemini-3.1-pro"]
            }
        }))
        .unwrap();
        let tracker = QuotaTracker::new();

        let zai =
            parse_header(build_cache_economics_header(&config, &tracker, "zai,glm-5.4").unwrap());
        assert_eq!(
            zai,
            CacheEconomicsHeader {
                tier: "zai,glm-5.4".to_string(),
                provider: "zai".to_string(),
                alpha: 0.10,
                beta: 1.0,
                effort_in_cache_key: true,
                effective_max_prompt_tokens: None,
                interval_remaining_pct: None,
                weekly_remaining_pct: None,
            }
        );

        let minimax = parse_header(
            build_cache_economics_header(&config, &tracker, "minimax,MiniMax-M4").unwrap(),
        );
        assert_eq!(
            minimax,
            CacheEconomicsHeader {
                tier: "minimax,MiniMax-M4".to_string(),
                provider: "minimax".to_string(),
                alpha: 0.10,
                beta: 1.25,
                effort_in_cache_key: false,
                effective_max_prompt_tokens: None,
                interval_remaining_pct: None,
                weekly_remaining_pct: None,
            }
        );

        let gemini = parse_header(
            build_cache_economics_header(&config, &tracker, "gemini,gemini-3.1-pro").unwrap(),
        );
        assert_eq!(
            gemini,
            CacheEconomicsHeader {
                tier: "gemini,gemini-3.1-pro".to_string(),
                provider: "gemini".to_string(),
                alpha: 0.10,
                beta: 1.0,
                effort_in_cache_key: false,
                effective_max_prompt_tokens: None,
                interval_remaining_pct: None,
                weekly_remaining_pct: None,
            }
        );

        assert!(build_cache_economics_header(&config, &tracker, "unknown").is_none());
    }

    #[test]
    fn provider_overrides_and_snake_case_aliases_take_precedence() {
        let config = load_config(json!({
            "Providers": [
                {
                    "name": "zai",
                    "api_base_url": "https://api.z.ai/v1",
                    "api_key": "zai-key",
                    "protocol": "responses",
                    "models": ["glm-5.4"],
                    "cacheReadDiscount": 0.25,
                    "cacheWriteMultiplier": 1.5,
                    "effortInCacheKey": false
                },
                {
                    "name": "minimax",
                    "api_base_url": "https://api.minimax.io/anthropic",
                    "api_key": "mm-key",
                    "protocol": "anthropic",
                    "models": ["MiniMax-M4"],
                    "cache_read_discount": 0.05
                }
            ],
            "Router": {
                "default": "zai,glm-5.4",
                "tiers": ["zai,glm-5.4", "minimax,MiniMax-M4"]
            }
        }))
        .unwrap();
        let tracker = QuotaTracker::new();

        let zai =
            parse_header(build_cache_economics_header(&config, &tracker, "zai,glm-5.4").unwrap());
        assert_eq!(zai.alpha, 0.25);
        assert_eq!(zai.beta, 1.5);
        assert!(!zai.effort_in_cache_key);

        let minimax = parse_header(
            build_cache_economics_header(&config, &tracker, "minimax,MiniMax-M4").unwrap(),
        );
        assert_eq!(minimax.alpha, 0.05);
        assert_eq!(minimax.beta, 1.25);
        assert!(!minimax.effort_in_cache_key);
    }

    #[test]
    fn validation_rejects_out_of_range_or_inconsistent_cache_economics() {
        let invalid_configs = [
            json!({"cacheReadDiscount": 0.0}),
            json!({"cacheReadDiscount": -0.1}),
            json!({"cacheReadDiscount": 1.01}),
            json!({"cacheWriteMultiplier": -0.01}),
            json!({"cacheWriteMultiplier": 10.01}),
            json!({"cacheWriteMultiplier": 0.0}),
            json!({"cacheWriteMultiplier": 0.05}),
            json!({"protocol": "anthropic", "cacheWriteMultiplier": 0.05}),
            json!({"protocol": "responses", "cacheWriteMultiplier": 0.05}),
            json!({"cacheReadDiscount": 0.5, "cacheWriteMultiplier": 0.4}),
        ];
        for overrides in invalid_configs {
            let mut provider = json!({
                "name": "p",
                "api_base_url": "https://api.example.test/v1",
                "api_key": "k",
                "models": ["m"]
            });
            for (k, v) in overrides.as_object().unwrap() {
                provider[k] = v.clone();
            }
            let err = load_config(json!({
                "Providers": [provider],
                "Router": {"default": "p,m", "tiers": ["p,m"]}
            }))
            .unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("cacheReadDiscount") || msg.contains("cacheWriteMultiplier"),
                "unexpected error for {overrides}: {msg}"
            );
        }

        // Non-finite values cannot be expressed in JSON; verify validate_provider_contracts directly.
        for bad_alpha in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut p: Provider = serde_json::from_value(json!({
                "name": "p",
                "api_base_url": "https://api.example.test/v1",
                "api_key": "k",
                "models": ["m"]
            }))
            .unwrap();
            p.cache_read_discount = Some(bad_alpha);
            assert!(validate_provider_contracts(&[p]).is_err());
        }
        for bad_beta in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut p: Provider = serde_json::from_value(json!({
                "name": "p",
                "api_base_url": "https://api.example.test/v1",
                "api_key": "k",
                "models": ["m"]
            }))
            .unwrap();
            p.cache_write_multiplier = Some(bad_beta);
            assert!(validate_provider_contracts(&[p]).is_err());
        }

        // Valid boundary values pass.
        assert!(load_config(json!({
            "Providers": [{
                "name": "p1",
                "api_base_url": "https://api.example.test/v1",
                "api_key": "k",
                "models": ["m"],
                "cacheReadDiscount": 1.0,
                "cacheWriteMultiplier": 1.0
            }, {
                "name": "p2",
                "api_base_url": "https://api.example.test/v1",
                "api_key": "k",
                "models": ["m"],
                "cacheReadDiscount": 1.0
            }, {
                "name": "p3",
                "api_base_url": "https://api.example.test/v1",
                "api_key": "k",
                "protocol": "anthropic",
                "models": ["m"],
                "cacheReadDiscount": 1.0
            }, {
                "name": "p4",
                "api_base_url": "https://api.example.test/v1",
                "api_key": "k",
                "models": ["m"],
                "cacheWriteMultiplier": 0.10
            }, {
                "name": "p5",
                "api_base_url": "https://api.example.test/v1",
                "api_key": "k",
                "models": ["m"],
                "cacheReadDiscount": 0.25,
                "cacheWriteMultiplier": 10.0
            }],
            "Router": {"default": "p1,m", "tiers": ["p1,m"]}
        }))
        .is_ok());
    }

    #[test]
    fn live_quota_snapshot_scales_effective_max_prompt_tokens_and_attaches_header() {
        let config = load_config(json!({
            "Providers": [{
                "name": "minimax",
                "api_base_url": "https://api.minimax.io/anthropic",
                "api_key": "mm-key",
                "protocol": "anthropic",
                "models": ["MiniMax-M4"]
            }],
            "Router": {
                "default": "minimax,MiniMax-M4",
                "tiers": ["minimax,MiniMax-M4"],
                "quotaSources": {
                    "minimax_plan": {
                        "kind": "file_snapshot",
                        "snapshotFile": "/tmp/minimax-quota.json",
                        "staleAfterMs": 60_000
                    }
                },
                "tierGates": {
                    "minimax,MiniMax-M4": {
                        "quotaSource": "minimax_plan",
                        "minIntervalRemainingPct": 20.0,
                        "minWeeklyRemainingPct": 25.0,
                        "maxPromptTokens": 100_000,
                        "maxPromptTokensAtFullQuota": 180_000
                    }
                }
            }
        }))
        .unwrap();
        let tracker = QuotaTracker::new();

        // Without snapshot, effective_max_prompt_tokens falls back to base maxPromptTokens.
        let before = parse_header(
            build_cache_economics_header(&config, &tracker, "minimax,MiniMax-M4").unwrap(),
        );
        assert_eq!(before.effective_max_prompt_tokens, Some(100_000));
        assert_eq!(before.interval_remaining_pct, None);
        assert_eq!(before.weekly_remaining_pct, None);

        // With 60% interval headroom (floor=20% => frac = (60-20)/(100-20) = 0.5) and
        // weekly 50% >= 25% guard, effective_max_prompt_tokens scales to 140_000.
        tracker.update("minimax_plan", QuotaSnapshot::new(Some(60.0), Some(50.0)));
        let mut response = (StatusCode::OK, "ok").into_response();
        attach_cache_economics_header(&mut response, &config, &tracker, "minimax,MiniMax-M4");

        let header = response
            .headers()
            .get(X_CCR_CACHE_ECONOMICS_HEADER)
            .expect("x-ccr-cache-economics header must be attached")
            .clone();
        let parsed = parse_header(header);
        assert_eq!(parsed.tier, "minimax,MiniMax-M4");
        assert_eq!(parsed.provider, "minimax");
        assert_eq!(parsed.alpha, 0.10);
        assert_eq!(parsed.beta, 1.25);
        assert!(!parsed.effort_in_cache_key);
        assert_eq!(parsed.effective_max_prompt_tokens, Some(140_000));
        assert_eq!(parsed.interval_remaining_pct, Some(60.0));
        assert_eq!(parsed.weekly_remaining_pct, Some(50.0));
    }
}
