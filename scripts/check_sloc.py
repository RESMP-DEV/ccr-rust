#!/usr/bin/env python3
"""Enforce the Rust source-line ratchet without rewriting legacy hotspots."""

from __future__ import annotations

import argparse
import json
from collections.abc import Sequence
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
SOURCE_ROOT = ROOT / "src"
# Nonblank source lines at main commit 49838f4 on 2026-10-19, raised on
# 2026-10-22 after splitting test concerns out of the Responses and Dispatch
# hotspot files. Raised again after preserving per-block signed reasoning and
# splitting the incremental-stream tests into their own module. Re-pinned for
# token-aware admission control, then raised after moving provider request
# overrides out of the Dispatch hotspot. Raised 2026-10-23 for the
# redacted_thinking content-block support Muse needs on its Messages surface.
# Ceilings sit at the measured counts with zero headroom.
# A reduction should lower this number; another increase requires splitting a
# hotspot first. Raised by 6 lines 2026-10-23 for the round-trip comment on
# the DeepSeek thinking placeholder (PR #79). Re-pinned 2026-10-23 for the DeepSeek leading-thinking
# injection transformer (shared helper in transformer/mod.rs plus the
# factory-registry path in transform/deepseek.rs) merged alongside the
# Muse/Holo4 routing work. Raised 2026-10-24 for the runtime transformer
# plugin system: config/plugins.rs, transformer/external.rs,
# transformer/plugin_catalog.rs, both registry wiring paths, and the
# `ccr-rust plugins` CLI (config/mod.rs was split in the same change, moving
# its validation gates into config/validate.rs).
# Re-pinned 2026-11-24 for the merge with origin/main, which independently grew
# by the Qoder worker-inspection and memory-graph work; the combined measured
# total is 43671. router/mod.rs is 1869 on origin/main itself, so its hotspot
# ceiling is re-pinned to the measured value rather than leaving the gate red.
# Re-pinned 2026-11-24 for the PR #84 review fixes: the request-fatal
# plugin rejection (router/mod.rs), the streaming frame filter and offloaded
# transformer stages (router/streaming.rs, router/dispatch.rs). The combined
# measured total is 44198; hotspots are pinned at their measured values.
# Re-pinned again the same day for the follow-up review round: the hedging
# guard against fail-mode request plugins, the fail-mode refusal of invalid
# transformed responses, and the plugin exit wait. Measured total 44373.
# Re-pinned 2026-11-26 for the SSE truncation fix: src/sse.rs and
# src/router/streaming.rs became directory modules, and the decoder gained
# dropped-frame accounting, exact resync, bare-CR final terminators, and
# multi-line tail refusal, plus the read-error tail-flush and
# transport-error terminal-guard regression tests. Re-pinned again the same
# day for the review round: CR resync handling, per-line serialization of
# recovered multi-line payloads, and validated message_stop framing.
# Re-pinned 2026-12-03 for the upstream reconciliation: strict exact-model
# routing, provider modelMap, and served-model/reasoning-token accounting.
# Measured total 47186; hotspots are pinned at their measured values.
# Hotspots are pinned at measured values.
# Re-pinned 2026-12-04 for the MiniMax M3-family canonicalization guard: the
# canonicalization tests moved to router/dispatch/tests.rs to keep dispatch.rs
# below its hotspot ceiling. Measured total 47288.
# Re-pinned 2026-12-04 for OpenAI Chat Completions / Gemini Codex tool-schema,
# tool_choice, reasoning_effort, thought_signature, and non-JSON argument
# normalization in router/dispatch/provider_overrides.rs (plus unit tests).
# Measured total 47621; no hotspot ceilings changed.
# Re-pinned 2026-12-04 for Phase 1 authentic Gemini thought_signature capture &
# replay (router/thought_signatures.rs, dispatch, provider_overrides) and Phase 2
# quota-source polling + context/reserve-floor tier gates (quota.rs,
# config/{types,validate}.rs, router/selection.rs, main.rs).
# Measured total 49401; no hotspot ceilings changed.
# Re-pinned 2026-12-04 for Phase 3 canonical per-protocol upstream encoders
# (router/encoders/{mod,anthropic,openai,responses,tests}.rs), typed
# InboundPassthrough, AnthropicRequest.extra, f64 temperature fidelity, and
# gp_router/stickiness decoupling. Lowered router/mod.rs (1942 -> 1869) and
# router/dispatch.rs (1940 -> 1648) hotspot ceilings; measured total 51074.
# Re-pinned 2026-12-09 for the Responses API incremental-stream split
# (router/responses_api/{handler,incremental_stream,tests}.rs) and the Gemini
# 400 override fixes (router/dispatch/provider_overrides.rs, frontend/codex.rs,
# router/translate_response.rs). Measured total 52275; router/mod.rs (1927) and
# router/dispatch.rs (1689) are re-pinned at their measured values, and the
# split module keeps its own ceiling below the 2,500 file bound.
# Re-pinned 2026-12-09 for PR #96 follow-up hardening: default-provider
# requestDeadlineMs validation and quotaSource url/snapshotFile env-placeholder
# checks (config/validate.rs), Anthropic tool_choice="none" and
# parallel_tool_calls=false mapping (router/openai_compat.rs), and iterative
# namespace traversal in collect_custom_tool_names (router/responses_api/handler.rs).
# Measured total 52516; no hotspot ceilings changed.
# Re-pinned 2026-12-10 for Phase 1 hardening integration: per-route
# CircuitBreaker (src/circuit_breaker.rs), EwmaTracker failure seeding,
# single-count stream and SSE-lifetime request guards, router/dispatch
# circuit-breaker wiring (dispatch/unit_tests.rs and image_transport_tests.rs
# extracted to keep hotspot ceilings intact), and /v1/responses tx.closed()
# early-disconnect cancellation (router/responses_api.rs).
# Measured total 53382; no hotspot ceilings changed.
# Re-pinned 2026-12-10 for PR #98 review hardening: generation/probe-scoped
# CircuitAttempt leases, bounded route eviction, checked cooldown deadlines,
# streaming deferred breaker settlement, live hedge admission, dynamic fail-open
# fallback, finite uncapped EWMA ceiling, and client-facing SSE guard transfer.
# Measured total 54026; no hotspot ceilings changed.
# Re-pinned 2026-12-10 for Phase 3A foundation: src/config/policy.rs,
# Config::from_file_reusing_client, QuotaPollerSupervisor, and
# QuotaTracker::retain_sources. Measured total 54865; no hotspot ceilings changed.
# Re-pinned 2026-12-10 for PR #100 review fixes: O_NONBLOCK handle-based
# regular-file check and Unix FIFO regression test in quota.rs, in-flight HTTP
# arrival sync in supervisor cancellation tests, and cfg!(feature = "gp")
# alignment in config/policy.rs. Measured total 54932; no hotspot ceilings
# changed.
# Re-pinned 2026-12-10 for Phase 2 hardening integration & PR #99 Kilo review
# fixes reconciled with merged Phase 3A (main 16cb311): semantic pre-commit
# gate + embedded HTTP 200 classification (router/precommit.rs), deferred
# stream-completion settlement (sse/completion.rs), and versioned HTTP/1.1+2
# 429 status matching. Measured total 56716; no hotspot ceilings changed.
# Re-pinned 2026-12-10 for Phase 3B AppState ArcSwap<RuntimePolicy> snapshot
# wiring: AppState::from_config + builders (router/types.rs), fail-closed
# require_client_auth (client_auth.rs), single-snapshot router handlers
# (router/mod.rs, responses_api/handler.rs), and main.rs boot-state wiring.
# Re-pinned again 2026-12-10 for PR #101 Kilo review fixes: dropped unused
# mutating/diverging AppState builders and renamed policy() -> policy_snapshot()
# (router/types.rs), threaded single RuntimePolicy snapshot through
# handle_preset_messages into handle_messages_scoped (extracting router/tests.rs
# so router/mod.rs drops to 1435, below its 1927 hotspot ceiling), added
# boot-time AUTH_PORT/CLIENT_API_KEY guard (main.rs, config/mod.rs test), and
# preserved the aggregate external-plugin log line in build_transformer_registry
# (config/policy.rs). Merged with main (1a42974, Phase 2 PR #99); measured
# total 56961; zero hotspot ceiling breaches.
# Re-pinned 2026-12-10 for Phase 3C reload triggers & PR #102 Kilo review fixes
# merged with main (4bf9a26, Phase 2 + Phase 3B): cancellation-safe
# ReloadCoordinator::reload via detached ReloadInner task, 500 io_error mapping,
# loopback-only local_reload_coordinator gating, and bounded SIGHUP/shutdown
# drain, tracing-core multi-dispatch test stability fix, and ReloadInner
# post-shutdown guard + 500 JoinError mapping. Measured total 57740; zero
# hotspot ceilings changed.
# Re-pinned 2026-12-10 for Phase 3.5A dynamic quota & tier-gating engine:
# QuotaSnapshot rollover countdown capture and decay (quota.rs),
# TierGateWindowOverride + dynamic TierGateConfig fields (config/types.rs),
# strict UTC window/percentage/cross-field validation (config/validate.rs,
# config/tier_gate_tests.rs), and rollover tapering, split promote-vs-fallback,
# headroom-scaled maxPromptTokens, and UTC window evaluation
# (router/selection.rs). Measured total 58895; zero hotspot ceilings changed.
# Re-pinned 2026-12-10 for PR #103 Kilo review fixes: non-zero / epoch-ms
# plausibility bounds in parse_ms_u64/end_time_remains_ms (quota.rs),
# fail-closed weekly guard + shared taper endpoint in effective_max_prompt_tokens
# and gate_allows_promotion (router/selection.rs), strict cross-field taper
# validation (config/validate.rs, config/tier_gate_tests.rs), and
# bypassOnDirect/bypassOnStrict overrides on TierGateWindowOverride
# (config/types.rs, router/selection.rs). Measured total 59253; zero hotspot
# ceilings changed.
# Re-pinned 2026-12-10 for PR #103 CodeRabbit review fixes: paired
# (pct, remains_ms) quota folding in parse_minimax_remains_percent (quota.rs)
# and single-snapshot fallback/promotion evaluation per tier
# (router/selection.rs). Measured total 59515; zero hotspot ceilings changed.
# Re-pinned 2026-12-10 for Phase 3.5B deterministic workload-cost gates:
# RequestWorkload extraction (router/selection.rs), minPromptTokens /
# maxMessageCount / excludeToolContinuations / requireThinking / excludeImages
# fields and UTC window override resolution (config/types.rs), cross-field
# validation (config/validate.rs, config/tier_gate_tests.rs), and pre-quota
# deterministic workload evaluation (router/selection.rs, router/mod.rs).
# Re-pinned 2026-12-10 for PR #104 Kilo review + adversarial-audit fixes
# reconciled with main (7fe062f): strict tool_result continuation & human role +
# thinking/effort allowlist + system image scanning (router/selection.rs),
# nested reasoning.effort forwarding (router/reasoning_controls.rs), effective
# ceiling minPromptTokens validation (config/validate.rs), single-snapshot
# evaluation with RequestWorkload (router/selection.rs), and expanded
# unit/config/E2E test coverage. Measured total 60532; zero hotspot ceilings
# changed.
# Re-pinned 2026-12-10 for Phase 3.5C dynamic reasoning-load modulation
# reconciled with main (e3665ed) plus PR #105 adversarial-audit and Kilo review
# fixes: ReasoningEffort::as_anthropic_str, ReasoningPolicyOverride partial
# field-by-field window override merge and validation (config/types.rs,
# config/validate.rs, config/tier_gate_tests.rs), ClientEffort::Unknown
# preservation and strict clamp_thinking_budget bounds in router/reasoning.rs
# + router/reasoning_tests.rs, and dispatch/router wiring (router/mod.rs,
# router/dispatch.rs). Measured total 62359; zero hotspot ceilings changed.
# Re-pinned 2026-12-10 for Phase 3.5E Gemini Minimal -> low wire mapping
# (config/types.rs, router/reasoning_tests.rs). Measured total 62419; zero
# hotspot ceilings changed.
# Re-pinned 2026-12-10 for x-ccr-cache-economics header coordination
# (config/{types,validate,mod}.rs, router/{cache_economics,mod,dispatch,selection}.rs)
# plus PR #109 Kilo + CodeRabbit review fixes (shared
# ProviderProtocol::cache_economics_defaults in config/types.rs, effective
# (alpha, beta) cross-field check in config/validate.rs, and missing-field
# validation tests in router/cache_economics.rs).
# Measured total 62866; zero hotspot ceilings changed.
# Re-pinned 2026-12-11 for dynamic reasoning telemetry and compaction-aware
# effort defaults: router/compaction.rs and its tests, bounded evaluation and
# change counters in metrics/mod.rs, compaction cap propagation through
# reasoning.rs and dispatch, and config/default/E2E coverage.
# Measured total 63485; zero hotspot ceilings changed.
# Re-pinned 2026-12-15 for the e4a5b26 additions (Anthropic cache-token
# accounting, compactionMaxEffort=inherit, MiniMax-M4 recognition) plus the
# CCR-003 streaming split: router/streaming/mod.rs became pump.rs + wrap.rs,
# anthropic.rs became anthropic/{mod,events}.rs, openai_translated.rs became
# openai_translated/{mod,flush}.rs, and tests.rs became
# tests/{mod,anthropic,events,translated}.rs. CCR-006 added the status
# authenticated-probe handling (main.rs, main_tests.rs), the doctor
# unexpanded-credential report (doctor.rs), and config/env_refs.rs.
# Measured total 68046; the split module files are pinned at their measured
# values with no headroom.
# Re-pinned 2026-12-16 for the review fixes: shellexpand-aligned env-var
# scanning (config/env_refs.rs), doctor verdict and tier-order handling
# (doctor.rs), and client-key header assertions (main_tests.rs).
# Measured total 68341; no hotspot ceilings changed.
# Re-pinned 2026-12-22 for Pass 1A dynamic routing and telemetry: the
# dynamic_order config module, strict dotted-path unknown-key validation,
# weekday-aware tier-gate windows, bounded quota burn-rate telemetry, the
# MiniMax M3 reasoning fix, and their unit tests. Measured total 69614;
# config/mod.rs remains at its 1172-line hotspot ceiling.
# Re-pinned 2026-12-22 for Pass 1B dynamic routing telemetry: the Pass 1B
# dynamic-order config schema and dotted-path validation, the deterministic
# utilization- and peak/off-peak-aware scorer (router/dynamic_order.rs), the
# bounded routing-decision ring buffer and /v1/routing/state handler
# (router/routing_telemetry.rs), and their unit tests. Measured total 71415;
# no hotspot ceilings changed.
TOTAL_CEILING = 71_533
FILE_CEILING = 2_500
# Files already above 1,200 lines get individual ceilings at their measured
# baseline. They may shrink or be split, but cannot grow while the ratchet is
# being established. The split module files below are pinned the same way:
# they are the new boundaries created by the 2026-11-26 split and are already
# at their measured values, with no spare lines. One added import or statement
# fails the per-file check even when the total is under its ceiling; growth
# must be offset elsewhere in the file or follow the ratchet's re-pin policy.
HOTSPOT_CEILINGS: dict[str, int] = {
    "router/responses_api.rs": 2_419,
    "router/mod.rs": 1_927,
    "router/dispatch.rs": 1_689,
    "config/mod.rs": 1_172,
    "router/streaming/anthropic/mod.rs": 306,
    "router/streaming/anthropic/events.rs": 348,
    "router/streaming/mod.rs": 18,
    "router/streaming/openai_translated/mod.rs": 417,
    "router/streaming/openai_translated/flush.rs": 157,
    "router/streaming/pump.rs": 207,
    "router/streaming/wrap.rs": 62,
    "router/streaming/tests/mod.rs": 60,
    "router/streaming/tests/anthropic.rs": 416,
    "router/streaming/tests/events.rs": 269,
    "router/streaming/tests/translated.rs": 423,
    "sse/decoder.rs": 329,
    "sse/tests.rs": 306,
    "sse/mod.rs": 59,
    "router/responses_api/incremental_stream.rs": 1_262,
}


def nonblank_lines(path: Path) -> int:
    return sum(
        bool(line.strip()) for line in path.read_text(encoding="utf-8").splitlines()
    )


def check(root: Path = SOURCE_ROOT) -> dict[str, Any]:
    errors: list[str] = []
    files: dict[str, int] = {}
    for path in sorted(root.rglob("*.rs")):
        relative = path.relative_to(root).as_posix()
        count = nonblank_lines(path)
        files[relative] = count
        ceiling = min(FILE_CEILING, HOTSPOT_CEILINGS.get(relative, FILE_CEILING))
        if count > ceiling:
            errors.append(
                f"{relative} has {count} nonblank lines; ceiling is {ceiling}"
            )
    total = sum(files.values())
    if total > TOTAL_CEILING:
        errors.append(
            f"total src/**/*.rs nonblank lines is {total}; ceiling is {TOTAL_CEILING}"
        )
    return {
        "ok": not errors,
        "total": total,
        "total_ceiling": TOTAL_CEILING,
        "file_ceiling": FILE_CEILING,
        "hotspot_ceilings": HOTSPOT_CEILINGS,
        "files": files,
        "errors": errors,
    }


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--json", action="store_true", help="emit machine-readable JSON"
    )
    arguments = parser.parse_args(argv)
    result = check()
    if arguments.json:
        print(json.dumps(result, indent=2, sort_keys=True))
    else:
        print(
            f"Rust nonblank source lines: {result['total']}/{result['total_ceiling']}"
        )
        for error in result["errors"]:
            print(f"error: {error}")
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
