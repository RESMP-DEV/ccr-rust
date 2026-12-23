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

fn minimax_m3_provider(protocol: ProviderProtocol) -> Provider {
    serde_json::from_value(json!({
        "name": "minimax-anthropic",
        "api_base_url": "https://api.minimax.io/anthropic",
        "api_key": "test-key",
        "protocol": protocol,
        "models": ["MiniMax-M3.1-Flash"]
    }))
    .expect("valid MiniMax provider")
}

#[test]
fn minimax_m3_policy_resolved_none_keeps_adaptive_and_clamps_to_low() {
    let provider = minimax_m3_provider(ProviderProtocol::Anthropic);
    let policy = ReasoningPolicyConfig {
        tool_continuation_max_effort: Some(ReasoningEffort::None),
        ..Default::default()
    };
    let ctx = ReasoningContext {
        policy: &policy,
        workload: RequestWorkload {
            is_tool_result_continuation: true,
            ..base_workload()
        },
        interval_remaining_pct: None,
        attempt_index: 0,
        is_hedge: false,
        active_requests: 0,
        is_strict: false,
        compaction: CompactionKind::None,
    };
    let mut body = json!({
        "model": "MiniMax-M3.1-Flash",
        "thinking": {"type": "enabled", "budget_tokens": 2048},
        "messages": []
    });

    assert!(apply_reasoning_policy(
        &provider,
        "minimax-anthropic,MiniMax-M3.1-Flash",
        &mut body,
        ClientEffort::Known(ReasoningEffort::High),
        &ctx
    ));
    assert_eq!(body["thinking"], json!({"type": "adaptive"}));
    assert_eq!(body["output_config"]["effort"], "low");
    assert_ne!(body["output_config"]["effort"], "none");
}

#[test]
fn minimax_m3_client_supplied_none_and_disabled_are_normalized() {
    let provider = minimax_m3_provider(ProviderProtocol::Openai);
    let policy = ReasoningPolicyConfig::default();
    let ctx = ReasoningContext {
        policy: &policy,
        workload: base_workload(),
        interval_remaining_pct: None,
        attempt_index: 0,
        is_hedge: false,
        active_requests: 0,
        is_strict: false,
        compaction: CompactionKind::None,
    };
    let mut body = json!({
        "model": "MiniMax-M3.1-Flash",
        "reasoning_effort": "none",
        "thinking": {"type": "disabled"},
        "messages": []
    });

    apply_reasoning_policy(
        &provider,
        "minimax-anthropic,MiniMax-M3.1-Flash",
        &mut body,
        ClientEffort::Known(ReasoningEffort::None),
        &ctx,
    );
    assert_eq!(body["reasoning_effort"], "low");
    assert_eq!(body["thinking"], json!({"type": "adaptive"}));

    let mut anthropic_body = json!({
        "model": "MiniMax-M3.1-Flash",
        "thinking": {"type": "disabled"},
        "output_config": {"effort": "none"},
        "messages": []
    });
    apply_reasoning_policy(
        &provider,
        "minimax-anthropic,MiniMax-M3.1-Flash",
        &mut anthropic_body,
        ClientEffort::Known(ReasoningEffort::None),
        &ctx,
    );
    assert_eq!(anthropic_body["thinking"], json!({"type": "adaptive"}));
    assert_ne!(anthropic_body["output_config"]["effort"], "none");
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

    assert_eq!(ReasoningEffort::Minimal.as_openai_str(false), "minimal");
    assert_eq!(ReasoningEffort::Minimal.as_openai_str(true), "low");
    assert_eq!(ReasoningEffort::Max.as_openai_str(false), "max");
    assert_eq!(ReasoningEffort::Max.as_openai_str(true), "xhigh");
    assert_eq!(ReasoningEffort::High.as_openai_str(true), "high");

    assert_eq!(ReasoningEffort::None.as_anthropic_str(), None);
    assert_eq!(ReasoningEffort::Minimal.as_anthropic_str(), Some("low"));
    assert_eq!(ReasoningEffort::Low.as_anthropic_str(), Some("low"));
    assert_eq!(ReasoningEffort::Medium.as_anthropic_str(), Some("medium"));
    assert_eq!(ReasoningEffort::High.as_anthropic_str(), Some("high"));
    assert_eq!(ReasoningEffort::Max.as_anthropic_str(), Some("max"));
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
        compaction: CompactionKind::None,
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
        compaction: CompactionKind::None,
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
        compaction: CompactionKind::None,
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
        compaction: CompactionKind::None,
    };
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::Max), &ctx_strict_bypass),
        None
    );

    let policy_no_bypass = ReasoningPolicyConfig {
        bypass_on_strict: false,
        ..policy.clone()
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
fn compaction_defaults_to_low_and_overrides_requested_high_effort() {
    let policy = ReasoningPolicyConfig {
        max_effort: Some(ReasoningEffort::Max),
        ..Default::default()
    };
    assert_eq!(policy.compaction_max_effort, Some(ReasoningEffort::Low));

    let ctx = ReasoningContext {
        policy: &policy,
        workload: base_workload(),
        interval_remaining_pct: None,
        attempt_index: 0,
        is_hedge: false,
        active_requests: 0,
        is_strict: false,
        compaction: CompactionKind::Codex,
    };
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::Max), &ctx),
        Some((ReasoningEffort::Low, "compaction"))
    );

    let openai = make_provider("https://api.openai.com/v1", ProviderProtocol::Openai);
    let mut body = json!({
        "model": "gpt-5",
        "reasoning_effort": "high",
        "messages": [{"role": "user", "content": "summary"}]
    });
    assert!(apply_reasoning_policy(
        &openai,
        "openai,gpt-5",
        &mut body,
        ClientEffort::Known(ReasoningEffort::High),
        &ctx
    ));
    assert_eq!(body["reasoning_effort"], "low");
}

#[test]
fn compaction_inherit_keeps_session_effort_on_effort_keyed_tiers() {
    // "inherit" (None): compaction keeps the session's medium effort instead
    // of flipping to low and changing the effort-keyed KV-cache prefix.
    let policy = ReasoningPolicyConfig {
        max_effort: Some(ReasoningEffort::Medium),
        compaction_max_effort: None,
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
        compaction: CompactionKind::Codex,
    };
    let zai = make_provider("https://api.z.ai/v1", ProviderProtocol::Openai);
    let mut body = json!({
        "model": "glm-5.4",
        "reasoning_effort": "medium",
        "messages": [{"role": "user", "content": "summary"}]
    });
    // Nothing to rewrite, so no mutation is reported and the effort is untouched.
    assert!(!apply_reasoning_policy(
        &zai,
        "zai,glm-5.4",
        &mut body,
        ClientEffort::Known(ReasoningEffort::Medium),
        &ctx
    ));
    assert_eq!(body["reasoning_effort"], "medium");
    // Control: the default Some(Low) cap is what flips this compaction request.
    let capped = ReasoningPolicyConfig {
        max_effort: Some(ReasoningEffort::Medium),
        ..Default::default()
    };
    let capped_ctx = ReasoningContext {
        policy: &capped,
        ..ctx
    };
    assert!(apply_reasoning_policy(
        &zai,
        "zai,glm-5.4",
        &mut body,
        ClientEffort::Known(ReasoningEffort::Medium),
        &capped_ctx
    ));
    assert_eq!(body["reasoning_effort"], "low");
    // A disabled compaction cap does not disable max_effort.
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::Max), &ctx),
        Some((ReasoningEffort::Medium, "max_effort"))
    );
    // The identical policy on a non-compaction turn reports no modulation
    // (medium is at, not above, max_effort).
    let normal = ReasoningContext {
        compaction: CompactionKind::None,
        ..ctx
    };
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::Medium), &normal),
        None
    );
}

#[test]
fn compaction_cap_composes_with_a_tighter_quota_cap() {
    let policy = ReasoningPolicyConfig {
        quota_low_interval_pct: Some(25.0),
        quota_low_max_effort: Some(ReasoningEffort::Minimal),
        ..Default::default()
    };
    let ctx = ReasoningContext {
        policy: &policy,
        workload: base_workload(),
        interval_remaining_pct: Some(10.0),
        attempt_index: 0,
        is_hedge: false,
        active_requests: 0,
        is_strict: false,
        compaction: CompactionKind::ClaudeCode,
    };
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::Max), &ctx),
        Some((ReasoningEffort::Minimal, "quota_low"))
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
        compaction: CompactionKind::None,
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
        ClientEffort::Absent,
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
        ClientEffort::Known(ReasoningEffort::High),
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
        ClientEffort::Known(ReasoningEffort::Max),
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
        compaction: CompactionKind::None,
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
        ClientEffort::Known(ReasoningEffort::High),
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
        compaction: CompactionKind::None,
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
        ClientEffort::Known(ReasoningEffort::High),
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
        ClientEffort::Absent,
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
        ClientEffort::Known(ReasoningEffort::High),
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
        ClientEffort::Known(ReasoningEffort::High),
        &ctx_disable
    ));
    assert_eq!(adaptive_body["thinking"]["budget_tokens"], 16000);
    assert_eq!(adaptive_body["output_config"]["effort"], "high");

    // force_adaptive_thinking also blocks budget clamping while still allowing non-None effort modulation.
    assert!(apply_reasoning_policy(
        &adaptive,
        "anthropic,claude-sonnet-4-6",
        &mut adaptive_body,
        ClientEffort::Known(ReasoningEffort::High),
        &ctx
    ));
    assert_eq!(adaptive_body["thinking"]["budget_tokens"], 16000);
    assert_eq!(adaptive_body["output_config"]["effort"], "medium");
}

#[test]
fn window_override_switches_reasoning_policy_by_utc_hour() {
    let gate: TierGateConfig = serde_json::from_value(json!({
        "reasoningPolicy": {
            "maxEffort": "medium",
            "toolContinuationMaxEffort": "low",
            "maxThinkingBudgetTokens": 4096,
            "retryStepDown": 1,
            "bypassOnStrict": false
        },
        "windowOverrides": [
            {
                "startHourUtc": 18,
                "endHourUtc": 23,
                "reasoningPolicy": {
                    "maxEffort": "max"
                }
            }
        ]
    }))
    .expect("valid TierGateConfig");

    let base_eff = gate.effective_at_utc_hour(12);
    let base_rp = base_eff.reasoning_policy.expect("base reasoningPolicy");
    assert_eq!(base_rp.max_effort, Some(ReasoningEffort::Medium));
    assert_eq!(base_rp.default_effort, None);
    assert_eq!(
        base_rp.tool_continuation_max_effort,
        Some(ReasoningEffort::Low)
    );
    assert_eq!(base_rp.max_thinking_budget_tokens, Some(4096));
    assert_eq!(base_rp.retry_step_down, 1);
    assert!(!base_rp.bypass_on_strict);

    let window_eff = gate.effective_at_utc_hour(20);
    let window_rp = window_eff
        .reasoning_policy
        .expect("merged override reasoningPolicy");
    assert_eq!(window_rp.max_effort, Some(ReasoningEffort::Max));
    assert_eq!(window_rp.default_effort, None);
    assert_eq!(
        window_rp.tool_continuation_max_effort,
        Some(ReasoningEffort::Low)
    );
    assert_eq!(window_rp.max_thinking_budget_tokens, Some(4096));
    assert_eq!(window_rp.retry_step_down, 1);
    assert!(!window_rp.bypass_on_strict);
}

fn make_anthropic_request(
    thinking: Option<serde_json::Value>,
    output_config: Option<serde_json::Value>,
    extra: serde_json::Map<String, serde_json::Value>,
) -> AnthropicRequest {
    AnthropicRequest {
        model: "claude-sonnet-4-6".to_string(),
        messages: Vec::new(),
        system: None,
        max_tokens: Some(4096),
        temperature: None,
        stream: None,
        tools: None,
        thinking,
        output_config,
        extra,
    }
}

#[test]
fn client_requested_effort_and_thinking_disabled_are_respected() {
    // Priority: native_responses > openai_chat > request output_config/extra > request.thinking.
    let mut extra = serde_json::Map::new();
    extra.insert("reasoning_effort".to_string(), json!("low"));
    extra.insert("reasoning".to_string(), json!({"effort": "minimal"}));
    let req_with_all = make_anthropic_request(
        Some(json!({"type": "disabled"})),
        Some(json!({"effort": "medium"})),
        extra,
    );
    let passthrough_native = InboundPassthrough {
        native_responses: Some(json!({"reasoning": {"effort": "xhigh"}})),
        openai_chat: Some(json!({"reasoning_effort": "high"})),
    };
    assert_eq!(
        client_requested_effort(&req_with_all, &passthrough_native),
        ClientEffort::Known(ReasoningEffort::Max)
    );

    let passthrough_chat_effort = InboundPassthrough {
        native_responses: None,
        openai_chat: Some(json!({"reasoning_effort": "high"})),
    };
    assert_eq!(
        client_requested_effort(&req_with_all, &passthrough_chat_effort),
        ClientEffort::Known(ReasoningEffort::High)
    );

    let passthrough_chat_reasoning = InboundPassthrough {
        native_responses: None,
        openai_chat: Some(json!({"reasoning": {"effort": "low"}})),
    };
    assert_eq!(
        client_requested_effort(&req_with_all, &passthrough_chat_reasoning),
        ClientEffort::Known(ReasoningEffort::Low)
    );

    let passthrough_chat_disabled = InboundPassthrough {
        native_responses: None,
        openai_chat: Some(json!({"thinking": {"type": "DISABLED"}})),
    };
    assert_eq!(
        client_requested_effort(
            &make_anthropic_request(None, None, Default::default()),
            &passthrough_chat_disabled
        ),
        ClientEffort::Known(ReasoningEffort::None)
    );
    let passthrough_chat_false = InboundPassthrough {
        native_responses: None,
        openai_chat: Some(json!({"thinking": false})),
    };
    assert_eq!(
        client_requested_effort(
            &make_anthropic_request(None, None, Default::default()),
            &passthrough_chat_false
        ),
        ClientEffort::Known(ReasoningEffort::None)
    );

    assert_eq!(
        client_requested_effort(&req_with_all, &InboundPassthrough::default()),
        ClientEffort::Known(ReasoningEffort::Medium)
    );

    let mut extra_effort = serde_json::Map::new();
    extra_effort.insert("reasoning_effort".to_string(), json!("low"));
    assert_eq!(
        client_requested_effort(
            &make_anthropic_request(None, None, extra_effort),
            &InboundPassthrough::default()
        ),
        ClientEffort::Known(ReasoningEffort::Low)
    );

    let mut extra_reasoning_obj = serde_json::Map::new();
    extra_reasoning_obj.insert("reasoning".to_string(), json!({"effort": "minimal"}));
    assert_eq!(
        client_requested_effort(
            &make_anthropic_request(None, None, extra_reasoning_obj),
            &InboundPassthrough::default()
        ),
        ClientEffort::Known(ReasoningEffort::Minimal)
    );

    // request.thinking disabled (object case-insensitive or boolean false) -> Known(None).
    for disabled_thinking in [
        json!({"type": "disabled"}),
        json!({"type": " Disabled "}),
        json!(false),
    ] {
        let req = make_anthropic_request(Some(disabled_thinking.clone()), None, Default::default());
        assert_eq!(
            client_requested_effort(&req, &InboundPassthrough::default()),
            ClientEffort::Known(ReasoningEffort::None)
        );
    }

    // Anthropic apply_reasoning_policy never injects output_config.effort when thinking is disabled.
    let anthropic = make_provider("https://api.anthropic.com/v1", ProviderProtocol::Anthropic);
    let policy = ReasoningPolicyConfig {
        default_effort: Some(ReasoningEffort::High),
        max_effort: Some(ReasoningEffort::Medium),
        tool_continuation_max_effort: Some(ReasoningEffort::Low),
        ..Default::default()
    };
    let ctx = ReasoningContext {
        policy: &policy,
        workload: RequestWorkload {
            is_tool_result_continuation: true,
            ..base_workload()
        },
        interval_remaining_pct: None,
        attempt_index: 0,
        is_hedge: false,
        active_requests: 0,
        is_strict: false,
        compaction: CompactionKind::None,
    };
    for disabled_thinking in [json!({"type": "Disabled"}), json!(false)] {
        let mut body = json!({
            "model": "claude-sonnet-4-6",
            "thinking": disabled_thinking,
            "messages": []
        });
        assert!(!apply_reasoning_policy(
            &anthropic,
            "anthropic,claude-sonnet-4-6",
            &mut body,
            ClientEffort::Absent,
            &ctx
        ));
        assert!(body.get("output_config").is_none());
    }
}

#[test]
fn synthetic_encoder_effort_does_not_defeat_default_effort() {
    let openai = make_provider("https://api.openai.com/v1", ProviderProtocol::Openai);
    let policy = ReasoningPolicyConfig {
        default_effort: Some(ReasoningEffort::Low),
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
        compaction: CompactionKind::None,
    };

    // Synthetic encoder default ("high" for e.g. deepseek-reasoner) when client_requested is None:
    // defaultEffort: "low" must overwrite it to "low".
    let mut synthetic_body = json!({
        "model": "deepseek-reasoner",
        "reasoning_effort": "high",
        "messages": [{"role": "user", "content": "hi"}]
    });
    assert!(apply_reasoning_policy(
        &openai,
        "deepseek,deepseek-reasoner",
        &mut synthetic_body,
        ClientEffort::Absent,
        &ctx
    ));
    assert_eq!(synthetic_body["reasoning_effort"], "low");

    // Genuine client-requested "high" with defaultEffort: "low" and no maxEffort preserves "high".
    let mut explicit_body = json!({
        "model": "deepseek-reasoner",
        "reasoning_effort": "high",
        "messages": [{"role": "user", "content": "hi"}]
    });
    assert!(!apply_reasoning_policy(
        &openai,
        "deepseek,deepseek-reasoner",
        &mut explicit_body,
        ClientEffort::Known(ReasoningEffort::High),
        &ctx
    ));
    assert_eq!(explicit_body["reasoning_effort"], "high");
}

#[test]
fn openai_forwarded_thinking_is_clamped_and_disabled_on_none() {
    let openai = make_provider("https://api.openai.com/v1", ProviderProtocol::Openai);
    let clamp_policy = ReasoningPolicyConfig {
        max_thinking_budget_tokens: Some(4096),
        ..Default::default()
    };
    let ctx_clamp = ReasoningContext {
        policy: &clamp_policy,
        workload: base_workload(),
        interval_remaining_pct: None,
        attempt_index: 0,
        is_hedge: false,
        active_requests: 0,
        is_strict: false,
        compaction: CompactionKind::None,
    };
    let mut clamped_body = json!({
        "model": "glm-5",
        "max_completion_tokens": 2048,
        "thinking": {"type": "enabled", "budget_tokens": 12000}
    });
    assert!(apply_reasoning_policy(
        &openai,
        "zai,glm-5",
        &mut clamped_body,
        ClientEffort::Absent,
        &ctx_clamp
    ));
    assert_eq!(clamped_body["thinking"]["budget_tokens"], 2047);

    // target_effort == Some(None) disables forwarded thinking object.
    let disable_policy = ReasoningPolicyConfig {
        tool_continuation_max_effort: Some(ReasoningEffort::None),
        max_thinking_budget_tokens: Some(4096),
        ..Default::default()
    };
    let ctx_disable = ReasoningContext {
        policy: &disable_policy,
        workload: RequestWorkload {
            is_tool_result_continuation: true,
            ..base_workload()
        },
        ..ctx_clamp
    };
    let mut disabled_body = json!({
        "model": "glm-5",
        "reasoning_effort": "high",
        "thinking": {"type": "enabled", "budget_tokens": 12000}
    });
    assert!(apply_reasoning_policy(
        &openai,
        "zai,glm-5",
        &mut disabled_body,
        ClientEffort::Known(ReasoningEffort::High),
        &ctx_disable
    ));
    assert_eq!(disabled_body["reasoning_effort"], "none");
    assert_eq!(disabled_body["thinking"], json!({"type": "disabled"}));

    // When no thinking object is present, ReasoningEffort::None does not inject one.
    let mut plain_openai = json!({
        "model": "gpt-5",
        "reasoning_effort": "high"
    });
    assert!(apply_reasoning_policy(
        &openai,
        "openai,gpt-5",
        &mut plain_openai,
        ClientEffort::Known(ReasoningEffort::High),
        &ctx_disable
    ));
    assert_eq!(plain_openai["reasoning_effort"], "none");
    assert!(plain_openai.get("thinking").is_none());
}

#[test]
fn retry_step_down_progresses_across_attempts_and_clamps_at_minimal() {
    let policy = ReasoningPolicyConfig {
        retry_step_down: 1,
        ..Default::default()
    };
    let mut ctx = ReasoningContext {
        policy: &policy,
        workload: base_workload(),
        interval_remaining_pct: None,
        attempt_index: 0,
        is_hedge: false,
        active_requests: 0,
        is_strict: false,
        compaction: CompactionKind::None,
    };

    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::High), &ctx),
        None
    );

    ctx.attempt_index = 1;
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::High), &ctx),
        Some((ReasoningEffort::Medium, "retry_step_down"))
    );

    ctx.attempt_index = 2;
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::High), &ctx),
        Some((ReasoningEffort::Low, "retry_step_down"))
    );

    ctx.attempt_index = 3;
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::High), &ctx),
        Some((ReasoningEffort::Minimal, "retry_step_down"))
    );

    ctx.attempt_index = 4;
    assert_eq!(
        resolve_target_effort(Some(ReasoningEffort::High), &ctx),
        Some((ReasoningEffort::Minimal, "retry_step_down"))
    );
}

#[test]
fn anthropic_minimal_effort_maps_to_low_on_wire() {
    let anthropic = make_provider("https://api.anthropic.com/v1", ProviderProtocol::Anthropic);

    // 1. quotaLowMaxEffort: minimal emits "low" (never "minimal") on Anthropic output_config.effort.
    let quota_policy = ReasoningPolicyConfig {
        quota_low_interval_pct: Some(25.0),
        quota_low_max_effort: Some(ReasoningEffort::Minimal),
        ..Default::default()
    };
    let ctx_quota = ReasoningContext {
        policy: &quota_policy,
        workload: base_workload(),
        interval_remaining_pct: Some(10.0),
        attempt_index: 0,
        is_hedge: false,
        active_requests: 0,
        is_strict: false,
        compaction: CompactionKind::None,
    };
    let mut quota_body = json!({
        "model": "claude-sonnet-4-6",
        "output_config": {"effort": "high"},
        "messages": []
    });
    assert!(apply_reasoning_policy(
        &anthropic,
        "anthropic,claude-sonnet-4-6",
        &mut quota_body,
        ClientEffort::Known(ReasoningEffort::High),
        &ctx_quota
    ));
    assert_eq!(quota_body["output_config"]["effort"], "low");

    // 2. retryStepDown stepping Low -> Minimal also emits "low" (never "minimal") on Anthropic.
    let retry_policy = ReasoningPolicyConfig {
        retry_step_down: 1,
        ..Default::default()
    };
    let ctx_retry = ReasoningContext {
        policy: &retry_policy,
        workload: base_workload(),
        interval_remaining_pct: None,
        attempt_index: 1,
        is_hedge: false,
        active_requests: 0,
        is_strict: false,
        compaction: CompactionKind::None,
    };
    let mut retry_body = json!({
        "model": "claude-sonnet-4-6",
        "output_config": {"effort": "low"},
        "messages": []
    });
    assert!(apply_reasoning_policy(
        &anthropic,
        "anthropic,claude-sonnet-4-6",
        &mut retry_body,
        ClientEffort::Known(ReasoningEffort::Low),
        &ctx_retry
    ));
    assert_eq!(retry_body["output_config"]["effort"], "low");
}

#[test]
fn unknown_or_non_string_client_effort_is_preserved_untouched() {
    let mut extra_unknown = serde_json::Map::new();
    extra_unknown.insert("reasoning_effort".to_string(), json!("ultra"));
    assert_eq!(
        client_requested_effort(
            &make_anthropic_request(None, None, extra_unknown),
            &InboundPassthrough::default()
        ),
        ClientEffort::Unknown
    );
    assert_eq!(
        client_requested_effort(
            &make_anthropic_request(None, Some(json!({"effort": 123})), Default::default()),
            &InboundPassthrough::default()
        ),
        ClientEffort::Unknown
    );
    assert_eq!(
        client_requested_effort(
            &make_anthropic_request(None, None, Default::default()),
            &InboundPassthrough {
                native_responses: Some(json!({"reasoning": {"effort": "ultra"}})),
                openai_chat: None,
            }
        ),
        ClientEffort::Unknown
    );
    assert_eq!(
        client_requested_effort(
            &make_anthropic_request(None, None, Default::default()),
            &InboundPassthrough {
                native_responses: None,
                openai_chat: Some(json!({"reasoning_effort": 42})),
            }
        ),
        ClientEffort::Unknown
    );
    // Explicit JSON null is treated as Absent, not Unknown.
    assert_eq!(
        client_requested_effort(
            &make_anthropic_request(None, Some(json!({"effort": null})), Default::default()),
            &InboundPassthrough::default()
        ),
        ClientEffort::Absent
    );

    // Unknown effort is not overwritten by defaultEffort / maxEffort, while budget clamping still runs.
    let policy = ReasoningPolicyConfig {
        default_effort: Some(ReasoningEffort::Low),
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
        compaction: CompactionKind::None,
    };

    let openai = make_provider("https://api.openai.com/v1", ProviderProtocol::Openai);
    let mut openai_body = json!({
        "model": "gpt-5",
        "reasoning_effort": "ultra",
        "messages": []
    });
    assert!(!apply_reasoning_policy(
        &openai,
        "openai,gpt-5",
        &mut openai_body,
        ClientEffort::Unknown,
        &ctx
    ));
    assert_eq!(openai_body["reasoning_effort"], "ultra");

    let anthropic = make_provider("https://api.anthropic.com/v1", ProviderProtocol::Anthropic);
    let mut anthropic_body = json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 8192,
        "thinking": {"type": "enabled", "budget_tokens": 16000},
        "output_config": {"effort": "ultra"},
        "messages": []
    });
    assert!(apply_reasoning_policy(
        &anthropic,
        "anthropic,claude-sonnet-4-6",
        &mut anthropic_body,
        ClientEffort::Unknown,
        &ctx
    ));
    assert_eq!(anthropic_body["output_config"]["effort"], "ultra");
    assert_eq!(anthropic_body["thinking"]["budget_tokens"], 4096);
}

#[test]
fn clamp_thinking_budget_skips_small_max_tokens_and_never_violates_floor() {
    let anthropic = make_provider("https://api.anthropic.com/v1", ProviderProtocol::Anthropic);
    let policy = ReasoningPolicyConfig {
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
        compaction: CompactionKind::None,
    };

    for max_tok in [1024_u64, 512_u64] {
        let mut body = json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": max_tok,
            "thinking": {"type": "enabled", "budget_tokens": 8000},
            "messages": []
        });
        assert!(!apply_reasoning_policy(
            &anthropic,
            "anthropic,claude-sonnet-4-6",
            &mut body,
            ClientEffort::Absent,
            &ctx
        ));
        assert_eq!(body["thinking"]["budget_tokens"], 8000);
    }
}

#[test]
fn gemini_minimal_effort_maps_to_low_on_wire() {
    let gemini = make_provider(
        "https://generativelanguage.googleapis.com/v1beta/openai",
        ProviderProtocol::Openai,
    );
    let policy = ReasoningPolicyConfig {
        hedge_max_effort: Some(ReasoningEffort::Minimal),
        retry_step_down: 1,
        ..Default::default()
    };

    // Case 1: hedgeMaxEffort = "minimal" emits reasoning_effort = "low" on Gemini.
    let ctx_hedge = ReasoningContext {
        policy: &policy,
        workload: base_workload(),
        interval_remaining_pct: None,
        attempt_index: 0,
        is_hedge: true,
        active_requests: 0,
        is_strict: false,
        compaction: CompactionKind::None,
    };
    let mut hedge_body = json!({
        "model": "gemini-4-hydrogen",
        "reasoning_effort": "high",
        "messages": [{"role": "user", "content": "hi"}]
    });
    assert!(apply_reasoning_policy(
        &gemini,
        "gemini-api,gemini-4-hydrogen",
        &mut hedge_body,
        ClientEffort::Known(ReasoningEffort::High),
        &ctx_hedge
    ));
    assert_eq!(hedge_body["reasoning_effort"], "low");

    // Case 2: retryStepDown = 1 stepping Low -> Minimal emits reasoning_effort = "low" on Gemini.
    let ctx_retry = ReasoningContext {
        attempt_index: 1,
        is_hedge: false,
        ..ctx_hedge
    };
    let mut retry_body = json!({
        "model": "gemini-4-hydrogen",
        "reasoning_effort": "low",
        "messages": [{"role": "user", "content": "hi"}]
    });
    assert!(apply_reasoning_policy(
        &gemini,
        "gemini-api,gemini-4-hydrogen",
        &mut retry_body,
        ClientEffort::Known(ReasoningEffort::Low),
        &ctx_retry
    ));
    assert_eq!(retry_body["reasoning_effort"], "low");
}
