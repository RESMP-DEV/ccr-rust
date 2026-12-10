// SPDX-License-Identifier: AGPL-3.0-or-later
//! Configuration validation gates applied by `Config::from_file`.
//!
//! Split out of `config/mod.rs` per the SLOC ratchet (split a hotspot
//! before growing it). Every gate here runs for every entry point (start,
//! validate, doctor), not just the validate subcommand.

use std::collections::HashSet;

use anyhow::Result;

use super::model_map;
use super::plugins::{PluginOnError, PluginStages, PluginsConfig};
use super::types::{
    EffectiveTierGate, ModelAliasTarget, Provider, ProviderProtocol, QuotaSourceKind,
    ReasoningPolicyConfig, RouterConfig, TierRetryConfig,
};
use super::ConfigFile;

pub(super) const REASONING_EFFORT_VALUES: &[&str] =
    &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Refuse to start when a provider credential failed environment expansion.
///
/// shellexpand only substitutes variables present in the process
/// environment. A router started outside the credential launcher (raw
/// `ccr-rust start` instead of `serve.py`) keeps the literal placeholder as
/// the key, and every provider then returns 401s indistinguishable from
/// expired credentials, which derails diagnosis (2026-09-23 incident).
/// The gate consumes the recorded expansion failures, so values that
/// expanded successfully are never rejected for their content.
/// Set `CCR_ALLOW_UNEXPANDED_CREDENTIALS=true` to override for
/// intentionally keyless local setups.
pub(super) fn validate_provider_credentials(
    config: &serde_json::Value,
    expansion_failures: &[(String, String)],
    allow_unexpanded: bool,
) -> Result<()> {
    if allow_unexpanded {
        return Ok(());
    }
    let providers = config
        .get("Providers")
        .and_then(serde_json::Value::as_array);
    let mut offenders: Vec<String> = Vec::new();
    if let Some(providers) = providers {
        for (index, provider) in providers.iter().enumerate() {
            let name = provider
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("?");
            let api_key_pointer = format!("/Providers/{index}/api_key");
            let header_prefix = format!("/Providers/{index}/extra_headers/");
            for (pointer, _error) in expansion_failures {
                if pointer == &api_key_pointer {
                    offenders.push(format!("provider '{name}' api_key"));
                } else if let Some(header) = pointer.strip_prefix(&header_prefix) {
                    offenders.push(format!("provider '{name}' header '{header}'"));
                }
            }
        }
    }
    if offenders.is_empty() {
        return Ok(());
    }
    offenders.sort();
    offenders.dedup();
    anyhow::bail!(
        "unexpanded credential references: {}. Start via the credential launcher (serve.py) \
         or export the referenced variables; requests would authenticate with the literal \
         placeholder and every provider would return 401. \
         Set CCR_ALLOW_UNEXPANDED_CREDENTIALS=true to override.",
        offenders.join(", ")
    );
}

pub(super) fn validate_provider_extra_headers(config: &serde_json::Value) -> Result<()> {
    let Some(providers) = config.get("Providers").and_then(|value| value.as_array()) else {
        return Ok(());
    };
    for (index, provider) in providers.iter().enumerate() {
        let Some(headers) = provider
            .get("extra_headers")
            .and_then(|value| value.as_object())
        else {
            continue;
        };
        let name = provider
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("?");
        for (header, value) in headers {
            reqwest::header::HeaderName::from_bytes(header.as_bytes()).map_err(|error| {
                anyhow::anyhow!(
                    "invalid extra_headers key for provider '{name}' at /Providers/{index}/{header}: {error}"
                )
            })?;
            let header_value = value.as_str().ok_or_else(|| {
                anyhow::anyhow!(
                    "invalid extra_headers value for provider '{name}' at /Providers/{index}/{header}: value must be a string"
                )
            })?;
            header_value
                .parse::<reqwest::header::HeaderValue>()
                .map_err(|error| {
                    anyhow::anyhow!(
                        "invalid extra_headers value for provider '{name}' at /Providers/{index}/{header}: {error}"
                    )
                })?;
        }
    }
    Ok(())
}

pub(super) fn validate_client_credentials(
    config: &serde_json::Value,
    expansion_failures: &[(String, String)],
    allow_unexpanded: bool,
) -> Result<()> {
    if allow_unexpanded {
        return Ok(());
    }
    if config.get("CLIENT_API_KEY").is_some()
        && expansion_failures
            .iter()
            .any(|(pointer, _error)| pointer == "/CLIENT_API_KEY")
    {
        anyhow::bail!(
            "unexpanded client API key reference: /CLIENT_API_KEY. Start via the credential \
             launcher or export CCR_CLIENT_API_KEY before exposing the API. Set \
             CCR_ALLOW_UNEXPANDED_CREDENTIALS=true to override for a loopback-only setup."
        );
    }
    Ok(())
}

pub(super) fn validate_client_listener(file: &ConfigFile) -> Result<()> {
    anyhow::ensure!(
        file.client_api_key.is_some() == file.auth_port.is_some(),
        "CLIENT_API_KEY and AUTH_PORT must be configured together: the normal HOST/PORT \
         listener stays unauthenticated for local clients, while AUTH_PORT requires the key"
    );
    anyhow::ensure!(
        file.auth_port != Some(file.port),
        "AUTH_PORT must differ from PORT so the authenticated endpoint cannot displace or gate \
         the existing local listener"
    );
    anyhow::ensure!(
        file.auth_host.parse::<std::net::IpAddr>().is_ok(),
        "AUTH_HOST must be an IP address"
    );
    validate_quota_and_tier_gates(file)?;
    Ok(())
}

fn contains_unexpanded_env_ref(text: &str) -> bool {
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            if end > 0 {
                return true;
            }
        }
        rest = after;
    }
    false
}

pub(super) fn validate_quota_and_tier_gates(config: &ConfigFile) -> Result<()> {
    validate_quota_and_tier_gates_with_override(
        config,
        super::allow_unexpanded_credentials_override(),
    )
}

fn validate_quota_and_tier_gates_with_override(
    config: &ConfigFile,
    allow_unexpanded: bool,
) -> Result<()> {
    let router = &config.router;
    for (name, src) in &router.quota_sources {
        anyhow::ensure!(
            !name.trim().is_empty(),
            "Router.quotaSources source name must be non-empty"
        );
        anyhow::ensure!(
            src.poll_interval_ms > 0,
            "Router.quotaSources '{name}' pollIntervalMs must be > 0"
        );
        anyhow::ensure!(
            src.stale_after_ms >= src.poll_interval_ms,
            "Router.quotaSources '{name}' staleAfterMs ({}) must be >= pollIntervalMs ({})",
            src.stale_after_ms,
            src.poll_interval_ms
        );
        anyhow::ensure!(
            src.request_timeout_ms > 0,
            "Router.quotaSources '{name}' requestTimeoutMs must be > 0"
        );
        match src.kind {
            QuotaSourceKind::MinimaxRemainsPercent => {
                let has_url = src
                    .url
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|url| !url.is_empty());
                anyhow::ensure!(
                    has_url,
                    "Router.quotaSources '{name}' (minimax_remains_percent) requires a non-empty url"
                );
            }
            QuotaSourceKind::FileSnapshot => {
                let has_file = src
                    .snapshot_file
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|path| !path.is_empty());
                anyhow::ensure!(
                    has_file,
                    "Router.quotaSources '{name}' (file_snapshot) requires a non-empty snapshotFile"
                );
            }
        }
        if !allow_unexpanded {
            for (field, value) in [
                ("apiKey", src.api_key.as_deref()),
                ("url", src.url.as_deref()),
                ("snapshotFile", src.snapshot_file.as_deref()),
            ] {
                if value.is_some_and(contains_unexpanded_env_ref) {
                    anyhow::bail!(
                        "unexpanded credential reference in Router.quotaSources '{name}' {field}. \
                         Start via the credential launcher or export the referenced variable. \
                         Set CCR_ALLOW_UNEXPANDED_CREDENTIALS=true to override."
                    );
                }
            }
        }
    }

    for (tier_key, gate) in &router.tier_gates {
        anyhow::ensure!(
            !tier_key.trim().is_empty() && tier_key == tier_key.trim(),
            "Router.tierGates key '{tier_key}' must be non-empty without surrounding whitespace"
        );
        let Some((provider, model)) = tier_key.split_once(',') else {
            anyhow::bail!("Router.tierGates key '{tier_key}' must be in 'provider,model' format");
        };
        anyhow::ensure!(
            !provider.is_empty()
                && !model.is_empty()
                && provider == provider.trim()
                && model == model.trim(),
            "Router.tierGates key '{tier_key}' must specify non-empty 'provider,model'"
        );
        if let Some(max_tokens) = gate.max_prompt_tokens {
            anyhow::ensure!(
                max_tokens > 0,
                "Router.tierGates '{tier_key}' maxPromptTokens must be > 0"
            );
        }
        if let Some(full_tokens) = gate.max_prompt_tokens_at_full_quota {
            anyhow::ensure!(
                full_tokens > 0,
                "Router.tierGates '{tier_key}' maxPromptTokensAtFullQuota must be > 0"
            );
        }
        if let Some(taper_ms) = gate.interval_reset_taper_window_ms {
            anyhow::ensure!(
                taper_ms > 0,
                "Router.tierGates '{tier_key}' intervalResetTaperWindowMs must be > 0"
            );
        }
        if let Some(src_name) = gate.quota_source.as_deref() {
            anyhow::ensure!(
                router.quota_sources.contains_key(src_name),
                "Router.tierGates '{tier_key}' references unknown quotaSource '{src_name}'"
            );
        }
        validate_pct_fields(
            tier_key,
            "base config",
            [
                ("minIntervalRemainingPct", gate.min_interval_remaining_pct),
                ("minWeeklyRemainingPct", gate.min_weekly_remaining_pct),
                (
                    "promoteMinIntervalRemainingPct",
                    gate.promote_min_interval_remaining_pct,
                ),
                (
                    "promoteMinWeeklyRemainingPct",
                    gate.promote_min_weekly_remaining_pct,
                ),
                (
                    "minIntervalRemainingPctAtReset",
                    gate.min_interval_remaining_pct_at_reset,
                ),
            ],
        )?;
        if gate.promote_min_interval_remaining_pct.is_some()
            || gate.promote_min_weekly_remaining_pct.is_some()
        {
            anyhow::ensure!(
                gate.quota_source.is_some(),
                "Router.tierGates '{tier_key}' promoteMin*RemainingPct requires quotaSource"
            );
        }
        if gate.interval_reset_taper_window_ms.is_some() {
            anyhow::ensure!(
                gate.quota_source.is_some(),
                "Router.tierGates '{tier_key}' intervalResetTaperWindowMs requires quotaSource"
            );
        }
        let base_eff = EffectiveTierGate {
            max_prompt_tokens: gate.max_prompt_tokens,
            max_prompt_tokens_at_full_quota: gate.max_prompt_tokens_at_full_quota,
            quota_source: gate.quota_source.as_deref(),
            min_interval_remaining_pct: gate.min_interval_remaining_pct,
            min_weekly_remaining_pct: gate.min_weekly_remaining_pct,
            promote_min_interval_remaining_pct: gate.promote_min_interval_remaining_pct,
            promote_min_weekly_remaining_pct: gate.promote_min_weekly_remaining_pct,
            interval_reset_taper_window_ms: gate.interval_reset_taper_window_ms,
            min_interval_remaining_pct_at_reset: gate.min_interval_remaining_pct_at_reset,
            bypass_on_direct: gate.bypass_on_direct,
            bypass_on_strict: gate.bypass_on_strict,
            promote_to_front: gate.promote_to_front,
            min_prompt_tokens: gate.min_prompt_tokens,
            max_message_count: gate.max_message_count,
            exclude_tool_continuations: gate.exclude_tool_continuations,
            require_thinking: gate.require_thinking,
            exclude_images: gate.exclude_images,
            reasoning_policy: gate.reasoning_policy.clone(),
        };
        validate_effective_tier_gate(tier_key, "base config", &base_eff)?;
        if let Some(policy) = gate.reasoning_policy.as_ref() {
            validate_reasoning_policy(
                tier_key,
                "base config",
                policy,
                gate.quota_source.is_some(),
            )?;
        }

        for (idx, ov) in gate.window_overrides.iter().enumerate() {
            let scope = format!("windowOverrides[{idx}]");
            anyhow::ensure!(
                ov.start_hour_utc < 24 && ov.end_hour_utc < 24,
                "Router.tierGates '{tier_key}' {scope} startHourUtc ({}) and endHourUtc ({}) must be < 24",
                ov.start_hour_utc,
                ov.end_hour_utc
            );
            anyhow::ensure!(
                ov.start_hour_utc != ov.end_hour_utc,
                "Router.tierGates '{tier_key}' {scope} startHourUtc and endHourUtc must differ (got {})",
                ov.start_hour_utc
            );
            if let Some(max_tokens) = ov.max_prompt_tokens {
                anyhow::ensure!(
                    max_tokens > 0,
                    "Router.tierGates '{tier_key}' {scope} maxPromptTokens must be > 0"
                );
            }
            if let Some(max_msgs) = ov.max_message_count {
                anyhow::ensure!(
                    max_msgs > 0,
                    "Router.tierGates '{tier_key}' {scope} maxMessageCount must be > 0"
                );
            }
            if let Some(full_tokens) = ov.max_prompt_tokens_at_full_quota {
                anyhow::ensure!(
                    full_tokens > 0,
                    "Router.tierGates '{tier_key}' {scope} maxPromptTokensAtFullQuota must be > 0"
                );
                anyhow::ensure!(
                    gate.quota_source.is_some(),
                    "Router.tierGates '{tier_key}' {scope} maxPromptTokensAtFullQuota requires quotaSource"
                );
            }
            if let Some(taper_ms) = ov.interval_reset_taper_window_ms {
                anyhow::ensure!(
                    taper_ms > 0,
                    "Router.tierGates '{tier_key}' {scope} intervalResetTaperWindowMs must be > 0"
                );
                anyhow::ensure!(
                    gate.quota_source.is_some(),
                    "Router.tierGates '{tier_key}' {scope} intervalResetTaperWindowMs requires quotaSource"
                );
            }
            if ov.promote_min_interval_remaining_pct.is_some()
                || ov.promote_min_weekly_remaining_pct.is_some()
            {
                anyhow::ensure!(
                    gate.quota_source.is_some(),
                    "Router.tierGates '{tier_key}' {scope} promoteMin*RemainingPct requires quotaSource"
                );
            }
            validate_pct_fields(
                tier_key,
                &scope,
                [
                    ("minIntervalRemainingPct", ov.min_interval_remaining_pct),
                    ("minWeeklyRemainingPct", ov.min_weekly_remaining_pct),
                    (
                        "promoteMinIntervalRemainingPct",
                        ov.promote_min_interval_remaining_pct,
                    ),
                    (
                        "promoteMinWeeklyRemainingPct",
                        ov.promote_min_weekly_remaining_pct,
                    ),
                    (
                        "minIntervalRemainingPctAtReset",
                        ov.min_interval_remaining_pct_at_reset,
                    ),
                ],
            )?;
            if let Some(ov_rp) = ov.reasoning_policy.as_ref() {
                let merged = ov_rp.apply_over(gate.reasoning_policy.as_ref());
                validate_reasoning_policy(tier_key, &scope, &merged, gate.quota_source.is_some())?;
            }
        }

        for hour in 0_u8..24 {
            let matching: Vec<usize> = gate
                .window_overrides
                .iter()
                .enumerate()
                .filter_map(|(idx, ov)| ov.matches_utc_hour(hour).then_some(idx))
                .collect();
            anyhow::ensure!(
                matching.len() <= 1,
                "Router.tierGates '{tier_key}' windowOverrides {:?} overlap at UTC hour {hour}",
                matching
            );
            if !matching.is_empty() {
                let eff = gate.effective_at_utc_hour(hour);
                validate_effective_tier_gate(
                    tier_key,
                    &format!("windowOverrides[{}] at UTC hour {hour}", matching[0]),
                    &eff,
                )?;
            }
        }
    }
    Ok(())
}

fn validate_pct_fields<'a>(
    tier_key: &str,
    scope: &str,
    fields: impl IntoIterator<Item = (&'a str, Option<f64>)>,
) -> Result<()> {
    for (field, value) in fields {
        if let Some(pct) = value {
            anyhow::ensure!(
                pct.is_finite() && (0.0..=100.0).contains(&pct),
                "Router.tierGates '{tier_key}' ({scope}) {field} must be finite and within 0.0..=100.0, got {pct}"
            );
        }
    }
    Ok(())
}

fn validate_effective_tier_gate(
    tier_key: &str,
    scope: &str,
    eff: &EffectiveTierGate<'_>,
) -> Result<()> {
    if let Some(max_msgs) = eff.max_message_count {
        anyhow::ensure!(
            max_msgs > 0,
            "Router.tierGates '{tier_key}' ({scope}) maxMessageCount must be > 0"
        );
    }
    if let (Some(min_tokens), Some((ceiling_field, ceiling))) = (
        eff.min_prompt_tokens,
        eff.max_prompt_tokens_at_full_quota
            .map(|v| ("maxPromptTokensAtFullQuota", v))
            .or_else(|| eff.max_prompt_tokens.map(|v| ("maxPromptTokens", v))),
    ) {
        anyhow::ensure!(
            min_tokens <= ceiling,
            "Router.tierGates '{tier_key}' ({scope}) minPromptTokens ({min_tokens}) must be <= {ceiling_field} ({ceiling})"
        );
    }
    if let Some(full) = eff.max_prompt_tokens_at_full_quota {
        anyhow::ensure!(
            full > 0,
            "Router.tierGates '{tier_key}' ({scope}) maxPromptTokensAtFullQuota must be > 0"
        );
        anyhow::ensure!(
            eff.quota_source.is_some(),
            "Router.tierGates '{tier_key}' ({scope}) maxPromptTokensAtFullQuota requires quotaSource"
        );
        let Some(base_max) = eff.max_prompt_tokens else {
            anyhow::bail!(
                "Router.tierGates '{tier_key}' ({scope}) maxPromptTokensAtFullQuota requires maxPromptTokens"
            );
        };
        anyhow::ensure!(
            full >= base_max,
            "Router.tierGates '{tier_key}' ({scope}) maxPromptTokensAtFullQuota ({full}) must be >= maxPromptTokens ({base_max})"
        );
    }
    if eff.interval_reset_taper_window_ms.is_some()
        || eff.min_interval_remaining_pct_at_reset.is_some()
    {
        anyhow::ensure!(
            eff.min_interval_remaining_pct.is_some()
                || eff.promote_min_interval_remaining_pct.is_some(),
            "Router.tierGates '{tier_key}' ({scope}) intervalResetTaperWindowMs / minIntervalRemainingPctAtReset requires minIntervalRemainingPct or promoteMinIntervalRemainingPct"
        );
    }
    if let Some(at_reset) = eff.min_interval_remaining_pct_at_reset {
        anyhow::ensure!(
            eff.quota_source.is_some(),
            "Router.tierGates '{tier_key}' ({scope}) minIntervalRemainingPctAtReset requires quotaSource"
        );
        anyhow::ensure!(
            eff.interval_reset_taper_window_ms.is_some(),
            "Router.tierGates '{tier_key}' ({scope}) minIntervalRemainingPctAtReset requires intervalResetTaperWindowMs"
        );
        if let Some(base_min) = eff.min_interval_remaining_pct {
            anyhow::ensure!(
                at_reset <= base_min,
                "Router.tierGates '{tier_key}' ({scope}) minIntervalRemainingPctAtReset ({at_reset}) must be <= minIntervalRemainingPct ({base_min})"
            );
        }
        if let Some(promo_min) = eff.promote_min_interval_remaining_pct {
            anyhow::ensure!(
                at_reset <= promo_min,
                "Router.tierGates '{tier_key}' ({scope}) minIntervalRemainingPctAtReset ({at_reset}) must be <= promoteMinIntervalRemainingPct ({promo_min})"
            );
        }
    }
    Ok(())
}

fn validate_reasoning_policy(
    tier_key: &str,
    scope: &str,
    policy: &ReasoningPolicyConfig,
    has_quota_source: bool,
) -> Result<()> {
    if let (Some(default_effort), Some(max_effort)) = (policy.default_effort, policy.max_effort) {
        anyhow::ensure!(
            default_effort <= max_effort,
            "Router.tierGates '{tier_key}' ({scope}) reasoningPolicy.defaultEffort ({}) must be <= maxEffort ({})",
            default_effort.as_canonical_str(),
            max_effort.as_canonical_str()
        );
    }
    anyhow::ensure!(
        policy.large_prompt_tokens.is_some() == policy.large_prompt_max_effort.is_some(),
        "Router.tierGates '{tier_key}' ({scope}) reasoningPolicy.largePromptTokens and largePromptMaxEffort must be set together"
    );
    if let Some(tokens) = policy.large_prompt_tokens {
        anyhow::ensure!(
            tokens > 0,
            "Router.tierGates '{tier_key}' ({scope}) reasoningPolicy.largePromptTokens must be > 0"
        );
    }
    anyhow::ensure!(
        policy.quota_low_interval_pct.is_some() == policy.quota_low_max_effort.is_some(),
        "Router.tierGates '{tier_key}' ({scope}) reasoningPolicy.quotaLowIntervalPct and quotaLowMaxEffort must be set together"
    );
    if let Some(pct) = policy.quota_low_interval_pct {
        anyhow::ensure!(
            has_quota_source,
            "Router.tierGates '{tier_key}' ({scope}) reasoningPolicy.quotaLowIntervalPct requires quotaSource"
        );
        anyhow::ensure!(
            pct.is_finite() && pct > 0.0 && pct <= 100.0,
            "Router.tierGates '{tier_key}' ({scope}) reasoningPolicy.quotaLowIntervalPct must be finite and within (0.0..=100.0], got {pct}"
        );
    }
    anyhow::ensure!(
        policy.high_concurrency_threshold.is_some() == policy.high_concurrency_max_effort.is_some(),
        "Router.tierGates '{tier_key}' ({scope}) reasoningPolicy.highConcurrencyThreshold and highConcurrencyMaxEffort must be set together"
    );
    if let Some(threshold) = policy.high_concurrency_threshold {
        anyhow::ensure!(
            threshold > 0,
            "Router.tierGates '{tier_key}' ({scope}) reasoningPolicy.highConcurrencyThreshold must be > 0"
        );
    }
    anyhow::ensure!(
        policy.retry_step_down <= 5,
        "Router.tierGates '{tier_key}' ({scope}) reasoningPolicy.retryStepDown ({}) must be <= 5",
        policy.retry_step_down
    );
    if let Some(budget) = policy.max_thinking_budget_tokens {
        anyhow::ensure!(
            budget >= 1024,
            "Router.tierGates '{tier_key}' ({scope}) reasoningPolicy.maxThinkingBudgetTokens ({budget}) must be >= 1024"
        );
    }
    Ok(())
}

/// Validate cross-field provider requirements before the router accepts traffic.
pub(crate) fn validate_provider_contracts(providers: &[Provider]) -> Result<()> {
    for provider in providers {
        if let Some(max_inflight) = provider.max_inflight {
            anyhow::ensure!(
                (1..=64).contains(&max_inflight),
                "provider '{}' maxInflight must be between 1 and 64, got {}",
                provider.name,
                max_inflight
            );
        }
        if let Some(max_inflight_tokens) = provider.max_inflight_tokens {
            anyhow::ensure!(
                (1_000..=4_000_000).contains(&max_inflight_tokens),
                "provider '{}' maxInflightTokens must be between 1000 and 4000000, got {}",
                provider.name,
                max_inflight_tokens
            );
        }
        if let Some(alpha) = provider.cache_read_discount {
            anyhow::ensure!(
                alpha.is_finite() && alpha > 0.0 && alpha <= 1.0,
                "provider '{}' cacheReadDiscount must be finite and in (0.0, 1.0], got {}",
                provider.name,
                alpha
            );
        }
        if let Some(beta) = provider.cache_write_multiplier {
            anyhow::ensure!(
                beta.is_finite() && (0.0..=10.0).contains(&beta),
                "provider '{}' cacheWriteMultiplier must be finite and in [0.0, 10.0], got {}",
                provider.name,
                beta
            );
        }
        let (default_alpha, default_beta, _) = provider.protocol.cache_economics_defaults();
        let effective_alpha = provider.cache_read_discount.unwrap_or(default_alpha);
        let effective_beta = provider.cache_write_multiplier.unwrap_or(default_beta);
        anyhow::ensure!(
            effective_beta >= effective_alpha,
            "provider '{}' effective cacheWriteMultiplier ({}) must be >= effective cacheReadDiscount ({})",
            provider.name,
            effective_beta,
            effective_alpha
        );
        model_map::validate(provider)?;
        let Some(reasoning_effort) = provider.force_reasoning_effort.as_deref() else {
            continue;
        };
        if provider.protocol != ProviderProtocol::Openai {
            anyhow::bail!(
                "provider '{}' force_reasoning_effort requires protocol 'openai'",
                provider.name
            );
        }
        if !REASONING_EFFORT_VALUES.contains(&reasoning_effort) {
            anyhow::bail!(
                "provider '{}' has invalid force_reasoning_effort '{}'; expected one of: {}",
                provider.name,
                reasoning_effort,
                REASONING_EFFORT_VALUES.join(", ")
            );
        }
    }
    Ok(())
}

/// Enforced in `Config::from_file` so every entry point (start, validate,
/// dashboard) rejects it, not just the validate subcommand: a zero
/// sweepCooldownMs would re-cascade the tier list back-to-back in an
/// unbounded hot loop whenever no Retry-After hint or hold cap applies.
pub(super) fn validate_retry_sweeps(router: &RouterConfig) -> Result<()> {
    let sweeps = &router.retry_sweeps;
    anyhow::ensure!(
        !(sweeps.enabled && sweeps.sweep_cooldown_ms == 0),
        "Router.retrySweeps.sweepCooldownMs must be > 0 when retrySweeps is enabled \
         (zero would re-cascade the tier list back-to-back in an unbounded hot loop)"
    );
    Ok(())
}

pub(super) fn validate_retry_budget(router: &RouterConfig) -> Result<()> {
    anyhow::ensure!(
        router.retry_budget_percent <= 100,
        "Router.retryBudgetPercent must be between 0 and 100, got {}",
        router.retry_budget_percent
    );
    Ok(())
}

fn routed_provider_names<'a>(router: &'a RouterConfig) -> HashSet<&'a str> {
    let mut names = HashSet::new();
    let mut add_route = |route: &'a str| {
        if let Some((provider, _)) = route.split_once(',') {
            let trimmed = provider.trim();
            if !trimmed.is_empty() {
                names.insert(trimmed);
            }
        }
    };
    add_route(&router.default);
    if let Some(bg) = router.background.as_deref() {
        add_route(bg);
    }
    if let Some(think) = router.think.as_deref() {
        add_route(think);
    }
    if let Some(tiers) = router.tiers.as_deref() {
        for route in tiers {
            add_route(route);
        }
    }
    for target in router.model_aliases.values() {
        add_route(target.route());
    }
    names
}

/// Enforced in `Config::from_file` alongside the other router invariants: a
/// deadline shorter than a tier's own first-event budget would truncate the
/// very prefill that budget exists to allow, so the deadline must clear the
/// largest configured per-tier first-event budget whenever it is enabled.
pub(super) fn validate_request_deadline(
    router: &RouterConfig,
    providers: &[Provider],
) -> Result<()> {
    if router.request_deadline_ms == 0 {
        return Ok(());
    }
    let default_first_event = TierRetryConfig::default().stream_first_event_timeout_ms;
    let explicit_max = router
        .tier_retries
        .values()
        .map(|tier| tier.stream_first_event_timeout_ms)
        .max()
        .unwrap_or(0);
    let routed = routed_provider_names(router);
    let provider_max = providers
        .iter()
        .filter(|provider| routed.is_empty() || routed.contains(provider.name.as_str()))
        .map(|provider| {
            let key = provider
                .tier_name
                .as_deref()
                .unwrap_or(provider.name.as_str());
            router
                .tier_retries
                .get(key)
                .map_or(default_first_event, |tier| {
                    tier.stream_first_event_timeout_ms
                })
        })
        .max()
        .unwrap_or(if router.tier_retries.is_empty() {
            default_first_event
        } else {
            0
        });
    let max_tier_first_event = explicit_max.max(provider_max);
    anyhow::ensure!(
        router.request_deadline_ms >= max_tier_first_event,
        "Router.requestDeadlineMs ({}) must be >= maximum tierRetries.streamFirstEventTimeoutMs ({})",
        router.request_deadline_ms,
        max_tier_first_event
    );
    Ok(())
}

/// Names of plugins that fail the request stage.
///
/// A hedge is built from the request before the primary's request stage has
/// finished, and it runs its own tier chain. A fail-mode request plugin
/// therefore cannot be honoured on the hedge path: the hedge tier may omit the
/// plugin and send the untransformed payload.
pub(super) fn fail_mode_request_plugins(plugins: &PluginsConfig) -> Vec<String> {
    plugins
        .plugins
        .iter()
        .filter(|(_, spec)| {
            matches!(spec.on_error, PluginOnError::Fail)
                && matches!(spec.stages, PluginStages::Request | PluginStages::Both)
        })
        .map(|(name, _)| name.clone())
        .collect()
}

pub(super) fn validate_hedging(router: &RouterConfig, plugins: &PluginsConfig) -> Result<()> {
    anyhow::ensure!(
        !(router.hedging.enabled && router.hedging.ttft_threshold_ms == 0),
        "Router.hedging.ttftThresholdMs must be > 0 when hedging is enabled"
    );
    if router.hedging.enabled {
        let conflicting = fail_mode_request_plugins(plugins);
        anyhow::ensure!(
            conflicting.is_empty(),
            "Router.hedging cannot be enabled with a fail-mode request plugin ({}): \
             a hedge is built from the untransformed request and could send it to a tier \
             whose chain omits the plugin",
            conflicting.join(", ")
        );
    }
    Ok(())
}

/// strictTierOrder serves the entire configured tier chain in order, so
/// topK (which truncates the EWMA-sampled candidate set) has no meaning
/// alongside it. Reject the combination instead of silently ignoring one of
/// two contradictory candidate-set controls.
pub(super) fn validate_tier_order_conflicts(router: &RouterConfig) -> Result<()> {
    anyhow::ensure!(
        !(router.strict_tier_order && router.top_k.is_some()),
        "Router.strictTierOrder and Router.topK cannot be combined: strict ordering \
         serves the full configured tier chain, so topK would be silently ignored"
    );
    Ok(())
}

/// strictDirect makes an explicit provider,model route the only candidate.
/// ignoreDirect disables those explicit routes entirely, so the two settings
/// cannot both be meaningful: reject the combination instead of letting one
/// silently win.
pub(super) fn validate_direct_routing_conflicts(router: &RouterConfig) -> Result<()> {
    anyhow::ensure!(
        !(router.strict_direct && router.ignore_direct),
        "Router.strictDirect and Router.ignoreDirect cannot be combined: strictDirect \
         requires explicit provider,model routes, which ignoreDirect disables"
    );
    Ok(())
}

pub(super) fn validate_model_aliases(router: &RouterConfig, providers: &[Provider]) -> Result<()> {
    for (alias, target) in &router.model_aliases {
        anyhow::ensure!(
            !alias.trim().is_empty() && alias == alias.trim() && !alias.contains(','),
            "Router.modelAliases alias '{alias}' must be a nonblank bare model name without surrounding whitespace"
        );
        let route = target.route();
        anyhow::ensure!(
            route == route.trim(),
            "Router.modelAliases target '{route}' has surrounding whitespace"
        );
        let Some((provider, model)) = route.split_once(',') else {
            anyhow::bail!(
                "Router.modelAliases target '{route}' must be an explicit provider,model route"
            );
        };
        anyhow::ensure!(
            !provider.is_empty()
                && !model.is_empty()
                && !model.contains(',')
                && provider == provider.trim()
                && model == model.trim()
                && providers.iter().any(|candidate| candidate.name == provider
                    && candidate
                        .models
                        .iter()
                        .any(|configured| configured == model)),
            "Router.modelAliases target '{route}' must name a configured provider,model route"
        );
        if let ModelAliasTarget::Detailed {
            display_name,
            description,
            ..
        } = target
        {
            for (field, value) in [("display_name", display_name), ("description", description)] {
                if let Some(text) = value {
                    anyhow::ensure!(
                        !text.trim().is_empty() && text == text.trim(),
                        "Router.modelAliases alias '{alias}' {field} must be nonblank without surrounding whitespace"
                    );
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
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
        assert!(
            validate_request_deadline(&routed_default.router, &routed_default.providers).is_err()
        );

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
}
