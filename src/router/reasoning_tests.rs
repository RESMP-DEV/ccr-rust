// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::config::{ProviderProtocol, ReasoningEffort, ReasoningPolicyConfig, TierGateConfig};
use serde_json::json;

fn make_provider(url: &str, protocol: ProviderProtocol) -> Provider {
    serde_json::from_value(json!({
        "name": "test-provider",
        "api_base_url": url,
        "api_key": "test-key",
        "protocol": protocol,
        "models": ["test-model"]
    }))
    .expect("valid provider")
}

fn base_workload() -> RequestWorkload {
    RequestWorkload {
        prompt_tokens: 1_000,
        message_count: 1,
        is_tool_result_continuation: false,
        has_thinking: true,
        has_images: false,
    }
}

#[test]
fn reasoning_effort_parse_ordering_step_down_and_gemini_mapping() {
    assert_eq!(ReasoningEffort::parse("none"), Some(ReasoningEffort::None));
    assert_eq!(
        ReasoningEffort::parse("Minimal"),
        Some(ReasoningEffort::Minimal)
    );
    assert_eq!(ReasoningEffort::parse("LOW"), Some(ReasoningEffort::Low));
    assert_eq!(
        ReasoningEffort::parse("medium"),
        Some(ReasoningEffort::Medium)
    );
    assert_eq!(ReasoningEffort::parse("high"), Some(ReasoningEffort::High));
    assert_eq!(ReasoningEffort::parse("max"), Some(ReasoningEffort::Max));
    assert_eq!(ReasoningEffort::parse("XHIGH"), Some(ReasoningEffort::Max));
    assert_eq!(ReasoningEffort::parse("unknown"), None);

    assert!(ReasoningEffort::None < ReasoningEffort::Minimal);
    assert!(ReasoningEffort::Minimal < ReasoningEffort::Low);
    assert!(ReasoningEffort::Low < ReasoningEffort::Medium);
    assert!(ReasoningEffort::Medium < ReasoningEffort::High);
    assert!(ReasoningEffort::High < ReasoningEffort::Max);

    assert_eq!(
        ReasoningEffort::Max.step_down_preserve_enabled(1),
        ReasoningEffort::High
    );
    assert_eq!(
        ReasoningEffort::High.step_down_preserve_enabled(2),
        ReasoningEffort::Low
    );
    assert_eq!(
        ReasoningEffort::Low.step_down_preserve_enabled(5),
        ReasoningEffort::Minimal
    );
    assert_eq!(
        ReasoningEffort::None.step_down_preserve_enabled(2),
        ReasoningEffort::None
    );

    assert_eq!(ReasoningEffort::Max.as_openai_str(false), "max");
    assert_eq!(ReasoningEffort::Max.as_openai_str(true), "xhigh");
    assert_eq!(ReasoningEffort::High.as_openai_str(true), "high");
}

#[test]
fn resolve_target_effort_picks_tightest_cap_and_applies_retry_step_down() {
    let policy = ReasoningPolicyConfig {
        default_effort: Some(ReasoningEffort::High),
        max_effort: Some(ReasoningEffort::Max),
        tool_continuation_max_effort: Some(ReasoningEffort::Medium),
        large_prompt_tokens: Some(50_000),
        large_prompt_max_effort: Some(ReasoningEffort::Low),
        quota_low_interval_pct: Some(25.0),
        quota_low_max_effort: Some(ReasoningEffort::Minimal),
        retry_step_down: 1,
        hedge_max_effort: Some(ReasoningEffort::Low),
        high_concurrency_threshold: Some(10),
        high_concurrency_max_effort: Some(ReasoningEffort::Medium),
        ..Default::default()
    };

    // No cap tighter than High -> requested High stays untouched on attempt 0.
    let ctx_plain = ReasoningContext {
        policy: &policy,
        workload: base_workload(),
        interval_remaining_pct: Some(80.0),
        attempt_index: 0,
        is_hedge: false,
        active_requests: 1,
        is_strict: false,
    };
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::High), &ctx_plain),
        None
    );
    // Omitted effort receives default_effort.
    assert_eq!(
        resolve_target_effort(None, &ctx_plain),
        Some((ReasoningEffort::High, "default_effort"))
    );

    // Tool continuation + large prompt + low quota: tightest cap is quota_low (Minimal).
    let ctx_all = ReasoningContext {
        policy: &policy,
        workload: RequestWorkload {
            prompt_tokens: 60_000,
            is_tool_result_continuation: true,
            ..base_workload()
        },
        interval_remaining_pct: Some(10.0),
        attempt_index: 0,
        is_hedge: true,
        active_requests: 12,
        is_strict: false,
    };
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::Max), &ctx_all),
        Some((ReasoningEffort::Minimal, "quota_low"))
    );

    // Large prompt beats tool continuation (Low < Medium).
    let ctx_prompt = ReasoningContext {
        interval_remaining_pct: Some(50.0),
        is_hedge: false,
        active_requests: 2,
        ..ctx_all
    };
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::High), &ctx_prompt),
        Some((ReasoningEffort::Low, "large_prompt"))
    );

    // Hedge + high concurrency: hedge (Low) beats high_concurrency (Medium).
    let ctx_hedge = ReasoningContext {
        policy: &policy,
        workload: base_workload(),
        interval_remaining_pct: Some(50.0),
        attempt_index: 0,
        is_hedge: true,
        active_requests: 10,
        is_strict: false,
    };
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::High), &ctx_hedge),
        Some((ReasoningEffort::Low, "hedge"))
    );

    // Retry step-down steps High -> Medium on attempt 1, and Low -> Minimal on attempt 1.
    let ctx_retry = ReasoningContext {
        attempt_index: 1,
        is_hedge: false,
        active_requests: 1,
        ..ctx_hedge
    };
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::High), &ctx_retry),
        Some((ReasoningEffort::Medium, "retry_step_down"))
    );
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::Minimal), &ctx_retry),
        None
    );

    // Omitted effort still enforces tightest cap instead of leaving uncapped.
    assert_eq!(
        resolve_target_effort(None, &ctx_hedge),
        Some((ReasoningEffort::Low, "hedge"))
    );
}

#[test]
fn resolve_target_effort_respects_bypass_on_strict() {
    let policy = ReasoningPolicyConfig {
        max_effort: Some(ReasoningEffort::Low),
        bypass_on_strict: true,
        ..Default::default()
    };
    let ctx_strict_bypass = ReasoningContext {
        policy: &policy,
        workload: base_workload(),
        interval_remaining_pct: None,
        attempt_index: 0,
        is_hedge: false,
        active_requests: 0,
        is_strict: true,
    };
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::Max), &ctx_strict_bypass),
        None
    );

    let policy_no_bypass = ReasoningPolicyConfig {
        bypass_on_strict: false,
        ..policy
    };
    let ctx_strict_apply = ReasoningContext {
        policy: &policy_no_bypass,
        ..ctx_strict_bypass
    };
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::Max), &ctx_strict_apply),
        Some((ReasoningEffort::Low, "max_effort"))
    );
}

#[test]
fn apply_reasoning_policy_handles_openai_gemini_and_force_override() {
    let policy = ReasoningPolicyConfig {
        default_effort: Some(ReasoningEffort::Max),
        tool_continuation_max_effort: Some(ReasoningEffort::Low),
        ..Default::default()
    };
    let ctx_fresh = ReasoningContext {
        policy: &policy,
        workload: base_workload(),
        interval_remaining_pct: None,
        attempt_index: 0,
        is_hedge: false,
        active_requests: 0,
        is_strict: false,
    };

    // Gemini OpenAI endpoint maps default Max -> "xhigh".
    let gemini = make_provider(
        "https://generativelanguage.googleapis.com/v1beta/openai",
        ProviderProtocol::Openai,
    );
    let mut gemini_body =
        json!({"model": "gemini-4", "messages": [{"role": "user", "content": "hi"}]});
    assert!(apply_reasoning_policy(
        &gemini,
        "gemini,gemini-4",
        &mut gemini_body,
        &ctx_fresh
    ));
    assert_eq!(gemini_body["reasoning_effort"], "xhigh");

    // Non-Gemini OpenAI maps tool continuation High -> "low".
    let openai = make_provider("https://api.openai.com/v1", ProviderProtocol::Openai);
    let mut openai_body = json!({
        "model": "gpt-5",
        "reasoning_effort": "high",
        "messages": [{"role": "tool", "content": "done"}]
    });
    let ctx_tool = ReasoningContext {
        workload: RequestWorkload {
            is_tool_result_continuation: true,
            ..base_workload()
        },
        ..ctx_fresh
    };
    assert!(apply_reasoning_policy(
        &openai,
        "openai,gpt-5",
        &mut openai_body,
        &ctx_tool
    ));
    assert_eq!(openai_body["reasoning_effort"], "low");

    // force_reasoning_effort skips modulation.
    let mut forced = make_provider("https://api.openai.com/v1", ProviderProtocol::Openai);
    forced.force_reasoning_effort = Some("max".to_string());
    let mut forced_body = json!({"model": "gpt-5", "reasoning_effort": "max"});
    assert!(!apply_reasoning_policy(
        &forced,
        "openai,gpt-5",
        &mut forced_body,
        &ctx_tool
    ));
    assert_eq!(forced_body["reasoning_effort"], "max");
}

#[test]
fn apply_reasoning_policy_handles_responses_preserving_summary() {
    let policy = ReasoningPolicyConfig {
        max_effort: Some(ReasoningEffort::Medium),
        ..Default::default()
    };
    let ctx = ReasoningContext {
        policy: &policy,
        workload: base_workload(),
        interval_remaining_pct: None,
        attempt_index: 0,
        is_hedge: false,
        active_requests: 0,
        is_strict: false,
    };
    let responses_provider =
        make_provider("https://api.openai.com/v1", ProviderProtocol::Responses);
    let mut body = json!({
        "model": "gpt-5",
        "reasoning": {"effort": "high", "summary": "detailed"},
        "input": [{"role": "user", "content": "hello"}]
    });
    assert!(apply_reasoning_policy(
        &responses_provider,
        "openai,gpt-5",
        &mut body,
        &ctx
    ));
    assert_eq!(body["reasoning"]["effort"], "medium");
    assert_eq!(body["reasoning"]["summary"], "detailed");
}

#[test]
fn apply_reasoning_policy_handles_anthropic_effort_budget_none_and_preserves_messages() {
    let anthropic = make_provider("https://api.anthropic.com/v1", ProviderProtocol::Anthropic);
    let policy = ReasoningPolicyConfig {
        max_effort: Some(ReasoningEffort::Medium),
        max_thinking_budget_tokens: Some(4096),
        ..Default::default()
    };
    let ctx = ReasoningContext {
        policy: &policy,
        workload: base_workload(),
        interval_remaining_pct: None,
        attempt_index: 0,
        is_hedge: false,
        active_requests: 0,
        is_strict: false,
    };

    let original_messages = json!([
        {"role": "user", "content": "solve"},
        {
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": "step 1", "signature": "sig_abc"},
                {"type": "redacted_thinking", "data": "opaque_xyz"},
                {"type": "text", "text": "partial"}
            ]
        },
        {"role": "user", "content": "continue"}
    ]);
    let mut body = json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 8192,
        "thinking": {"type": "enabled", "budget_tokens": 16000},
        "output_config": {"effort": "high", "format": {"type": "json_schema"}},
        "messages": original_messages.clone()
    });
    assert!(apply_reasoning_policy(
        &anthropic,
        "anthropic,claude-sonnet-4-6",
        &mut body,
        &ctx
    ));
    assert_eq!(body["output_config"]["effort"], "medium");
    assert_eq!(
        body["output_config"]["format"],
        json!({"type": "json_schema"})
    );
    assert_eq!(body["thinking"]["budget_tokens"], 4096);
    assert_eq!(body["messages"], original_messages);

    // Budget cap also respects max_tokens when max_tokens > 1024 and clamped >= max_tokens.
    let mut small_max = json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 2048,
        "thinking": {"type": "enabled", "budget_tokens": 8000},
        "messages": []
    });
    assert!(apply_reasoning_policy(
        &anthropic,
        "anthropic,claude-sonnet-4-6",
        &mut small_max,
        &ctx
    ));
    assert_eq!(small_max["thinking"]["budget_tokens"], 2047);

    // ReasoningEffort::None disables thinking and strips empty output_config.
    let disable_policy = ReasoningPolicyConfig {
        tool_continuation_max_effort: Some(ReasoningEffort::None),
        ..Default::default()
    };
    let ctx_disable = ReasoningContext {
        policy: &disable_policy,
        workload: RequestWorkload {
            is_tool_result_continuation: true,
            ..base_workload()
        },
        ..ctx
    };
    let mut disable_body = json!({
        "model": "claude-sonnet-4-6",
        "thinking": {"type": "enabled", "budget_tokens": 4096},
        "output_config": {"effort": "high"},
        "messages": original_messages.clone()
    });
    assert!(apply_reasoning_policy(
        &anthropic,
        "anthropic,claude-sonnet-4-6",
        &mut disable_body,
        &ctx_disable
    ));
    assert_eq!(disable_body["thinking"], json!({"type": "disabled"}));
    assert!(disable_body.get("output_config").is_none());
    assert_eq!(disable_body["messages"], original_messages);

    // force_adaptive_thinking blocks both disabling thinking and budget clamping.
    let mut adaptive = anthropic;
    adaptive.force_adaptive_thinking = true;
    let mut adaptive_body = json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 8192,
        "thinking": {"type": "enabled", "budget_tokens": 16000},
        "output_config": {"effort": "high"}
    });
    assert!(!apply_reasoning_policy(
        &adaptive,
        "anthropic,claude-sonnet-4-6",
        &mut adaptive_body,
        &ctx_disable
    ));
    assert_eq!(adaptive_body["thinking"]["budget_tokens"], 16000);
    assert_eq!(adaptive_body["output_config"]["effort"], "high");

    // force_adaptive_thinking also blocks budget clamping while still allowing non-None effort modulation.
    assert!(apply_reasoning_policy(
        &adaptive,
        "anthropic,claude-sonnet-4-6",
        &mut adaptive_body,
        &ctx
    ));
    assert_eq!(adaptive_body["thinking"]["budget_tokens"], 16000);
    assert_eq!(adaptive_body["output_config"]["effort"], "medium");
}

#[test]
fn window_override_switches_reasoning_policy_by_utc_hour() {
    let gate: TierGateConfig = serde_json::from_value(json!({
        "reasoningPolicy": {
            "maxEffort": "medium"
        },
        "windowOverrides": [
            {
                "startHourUtc": 18,
                "endHourUtc": 23,
                "reasoningPolicy": {
                    "maxEffort": "max",
                    "defaultEffort": "high"
                }
            }
        ]
    }))
    .expect("valid TierGateConfig");

    let base_eff = gate.effective_at_utc_hour(12);
    assert_eq!(
        base_eff.reasoning_policy.and_then(|p| p.max_effort),
        Some(ReasoningEffort::Medium)
    );
    assert_eq!(
        base_eff.reasoning_policy.and_then(|p| p.default_effort),
        None
    );

    let window_eff = gate.effective_at_utc_hour(20);
    assert_eq!(
        window_eff.reasoning_policy.and_then(|p| p.max_effort),
        Some(ReasoningEffort::Max)
    );
    assert_eq!(
        window_eff.reasoning_policy.and_then(|p| p.default_effort),
        Some(ReasoningEffort::High)
    );
}
