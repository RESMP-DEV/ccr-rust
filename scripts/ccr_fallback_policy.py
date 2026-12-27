#!/usr/bin/env python3
"""Derive registered CCR configurations from one shared fallback policy."""

from __future__ import annotations

import argparse
import copy
import hashlib
import http.client
import json
import os
import re
import shutil
import signal
import ssl
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

ROOT = Path.home() / ".claude-code-router"
ENV_REF = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}")
# The live policy JSON is operator-editable state, not an approval authority.
# Main-machine routes and listener ownership are pinned here so an agent can
# repair credentials or consumer drift, but cannot expand routing by editing
# JSON. Route changes require a source change, tests, and live qualification.
MACHINE_ROOT = ROOT
# Per-route streaming first-event budgets, in milliseconds.
#
# The Strata routes serve a 1,048,576-token context and a cold full-window
# prefill measured 343.7 s at 1,013,393 prompt tokens, so their first-event
# budget must clear that measurement. Every other tier uses the router's own
# per-tier default, which is stated here rather than left implicit.
MACHINE_TIER_FIRST_EVENT_TIMEOUT_MS: dict[str, int] = {
    "strata-b550,qwen4-35b-a3b-strata": 600_000,
    "strata-b550-b,qwen4-35b-a3b-strata": 600_000,
}

# The first-event budget for every tier not listed above.
MACHINE_DEFAULT_FIRST_EVENT_TIMEOUT_MS = 120_000

# True per-request cascade deadline. It must be at least the largest per-tier
# first-event budget so the 600 s Strata prefill is expressible; 1800 s is the
# review profile's own wall-clock budget, so a fully hung cascade surfaces at
# the profile boundary instead of running past it.
MACHINE_REQUEST_DEADLINE_MS = 1_800_000

# Registered listener ports for the four machine consumers. Live
# /health?details=1 attestation uses these; a consumer without a registered
# port reports "not_checked" instead of probing an arbitrary port.
MACHINE_CONSUMER_PORTS: dict[str, int] = {
    "config.json": 3456,
    "config-auth.json": 3461,
    "workers.json": 3457,
    "reviewers.json": 3458,
}
HEALTH_TIMEOUT_SECONDS = 1.5
VALIDATOR_TIMEOUT_SECONDS = 30.0

MACHINE_ROUTE_CHAIN: tuple[str, ...] = (
    # 2026-12-04 user direction: MiniMax M4 is a direct-only first judgment
    # seat (kept out of Router.tiers so parallel workers and long-context main
    # loops do not burn the ~$3.20/5h Token Plan M4 budget). MiniMax-M3.1-Flash
    # is the flat-rate cloud tier (~15-17x more tokens per unit of MiniMax
    # quota than M4) behind GLM-5.4; GLM-5.3-Flash sits ahead of M3.1-Flash
    # for main/auth/OCR overflow and leads the workers lane.
    # 2026-12-09: the two dead seats left the chain. `zai-alt,glm-5.4` and
    # `local35,/Users/kearm/models/Qwen4-35B-A3B-MLX-GPTQ-MXFP4` are now
    # registered-not-routed; MACHINE_REGISTERED_NOT_ROUTED records the exact
    # restore condition of each. Measured in the router's own stderr logs
    # over 2026-12-07 to 2026-12-09: local35 was attempted 1,099 times and
    # failed all 1,099 with the connection refused, because the resident
    # mlx_lm server cannot start while torch-guard raises
    # LocalTorchBlockedError inside importlib.util.find_spec("torch") during
    # the transformers import (that server's own log stops at 2026-12-07
    # 18:22 local); zai-alt was attempted 669 times and took 466 rate-limit
    # hits with no success after 2026-12-07 08:41 UTC, because the Z.AI weekly
    # window behind that second key is exhausted until 2026-12-12 11:25.
    # Neither seat could serve a request, so keeping them in the chain only
    # produced capacity noise. The remaining tiers keep their order and their
    # definitions.
    # 2026-12-04 user direction: GLM-5.3-Flash is a real cheap route. It is no
    # longer rewritten to glm-5.4 in the provider modelMap.
    # 2026-12-24 checkpoint: Z.AI publishes GLM-5.3-Flash at one quarter of
    # the GLM-5.4 credit rate until 2026-12-24 and one half of that rate after
    # that date, on one shared pool. Re-examine this entry on 2026-12-24 and
    # keep the route unless that re-examination says otherwise: half the
    # GLM-5.4 rate is still expected to be worth it, so there is no hard stop
    # and nothing is scheduled for removal. This comment records a review date
    # only and changes no route, pin, provider definition, or behavior.
    "zai,glm-5.3-flash",
    # 2026-12-04 user direction: MiniMax-M3.1-Flash is the flat-rate
    # task-worker fallback and shared cloud tier behind GLM-5.4, leaving
    # ~80% of each MiniMax 5-hour window open for explicit MiniMax-M4 judgment
    # calls while preserving Z.AI quota for main and hard-worker escalations.
    "minimax,MiniMax-M3.1-Flash",
    # 2026-11-23 user direction: GLM-5.4 supersedes GLM-5.3 as the Z.AI
    # coding-plan model and is the Z.AI vision head: a live two-color PNG
    # probe through the exact Responses endpoint CCR uses returned
    # `left=red, right=blue` and `left=green, right=yellow`, while `glm-5.3`
    # answered that it could not see any image content. Evidence:
    # evidence/glm54-vision-qualification-20261123.md.
    "zai,glm-5.4",
    # 2026-12-04 user direction: a second named Z.AI key option for GLM.
    # zai-alt is a separate key and account, not another seat of the same
    # plan, and it is a lower-priority option rather than an equal lever: it
    # sat behind the primary coding-plan key so the chain only reached it
    # after the zai tier failed, and it stayed ahead of the paid-per-query
    # cloud fallback. 2026-12-09: it left the chain because the Z.AI weekly
    # window behind that second key is exhausted until 2026-12-12 11:25, so
    # every attempt returned a rate limit instead of an answer. The provider
    # stays registered so a dated re-approval restores it without rewiring
    # credentials.
    # 2026-12-02 user direction: Gemini 4 Hydrogen was the paid-per-query
    # cloud fallback, placed below all flat-rate tiers on 2026-12-04 and
    # made the final tier on 2026-12-09. Evidence:
    # evidence/google-gemini-fallback-baseline-20261202.md.
    # 2026-12-14: gemini-api,gemini-4-hydrogen left the chain. Its
    # prepayment is unfunded, so every attempt answered 402 and was counted
    # as a tracked failure that pushed each 429 cascade on to a 503. The
    # provider stays registered; see MACHINE_REGISTERED_NOT_ROUTED.
    # 2026-12-26: restore the keyed B550 Strata lane as the shared
    # lowest-priority spillover tier. Its context gate has no quota source, so
    # only the model's 1,044,480-token ceiling can make it ineligible.
    "strata-b550,qwen4-35b-a3b-strata",
)

# Providers that stay registered in MACHINE_SHARED_PROVIDERS but are not
# routed by MACHINE_ROUTE_CHAIN. Each entry names the exact condition that
# restores the provider to the shared chain, so a dated re-approval needs no
# credential rewiring and no provider definition change. The anomaly monitor
# reads this map to report a capacity-unavailable seat instead of letting a
# dead provider look like a healthy one.
MACHINE_REGISTERED_NOT_ROUTED: dict[str, str] = {
    # Retired 2026-12-09 by user direction: there is no plan to use or restore
    # this seat. Its server log (~/.local/state/local35-mxfp4/logs/server.log)
    # stops at 2026-12-07 18:22 local with LocalTorchBlockedError raised inside
    # importlib.util.find_spec("torch") during the transformers import, so
    # every request to 127.0.0.1:8082 was refused for 1,099 consecutive
    # attempts through 2026-12-09. The replacement lane is the B550 Strata
    # build (strata-b550,qwen4-35b-a3b-strata) once that host and its tunnel
    # are back, not this local MLX server. Do not re-add local35 without a new
    # dated user direction.
    "local35": (
        "retired 2026-12-09 by user direction; do not restore. Superseded by"
        " strata-b550,qwen4-35b-a3b-strata when the B550 lane returns"
    ),
    # 2026-12-14: the paid-per-query Gemini key is unfunded. Every attempt
    # answered HTTP 402, which the retry model counts as a tracked failure,
    # so each all-rate-limited cascade turned its synthesized 429 into a
    # 503. The provider definition is untouched so funding restores it
    # without rewiring credentials.
    "gemini-api": (
        "restore once the Gemini API prepayment is funded and a live probe returns 200"
    ),
}

MACHINE_CONSUMERS: dict[str, str] = {
    # 2026-12-04 user direction: main, auth, and OCR keep GLM-5.4 as the
    # primary driver. 2026-12-24 operator direction: parallelizable task
    # workers start on GLM-5.3-Flash, with MiniMax DeepSeek-Flash, GLM-5.4,
    # and the M3.1-Flash reserve behind it for cheaper overflow and quota
    # scarcity; MiniMax M4 stays a direct-only first judgment seat below.
    "config.json": "zai,glm-5.4",
    "config-auth.json": "zai,glm-5.4",
    # 2026-12-24 operator direction: the task-worker lane is
    # GLM-5.3-Flash-first with an exact five-tier order
    # (zai,glm-5.3-flash -> minimax,DeepSeek-Flash -> zai,glm-5.4 ->
    # minimax,MiniMax-M3.1-Flash -> strata-b550,qwen4-35b-a3b-strata),
    # dynamic tier ordering, and sticky sessions. The keyed B550 Strata lane
    # is the shared chain's lowest-priority spillover tier.
    "workers.json": "zai,glm-5.3-flash",
    # The reviewers lane keeps its distinct code-review route, but that route
    # is no longer the default: the lane now defaults to GLM-5.4 and the
    # OpenRouter pin moves to a direct-only seat below. SenseNova is not
    # inserted because that consumer is review traffic, and the user
    # explicitly excluded SenseNova from review work.
    "reviewers.json": "zai,glm-5.4",
}
# Additional routes are private seats ahead of the shared chain. Main and auth
# place MiniMax M4 behind both flat-rate Z.AI tiers (glm-5.4 then glm-5.3-flash)
# so M4 only activates for primary interactive sessions when Z.AI is out, while
# workers and OCR never inherit M4 as an automatic fallback tier.
MACHINE_CONSUMER_ADDITIONAL_ROUTES: dict[str, tuple[str, ...]] = {
    "config.json": (
        "minimax,DeepSeek-Flash",
        "zai,glm-5.3-flash",
        "minimax,MiniMax-M4",
    ),
    "config-auth.json": (
        "minimax,DeepSeek-Flash",
        "zai,glm-5.3-flash",
        "minimax,MiniMax-M4",
    ),
    "workers.json": ("minimax,DeepSeek-Flash",),
}
# 2026-12-24 operator direction: workers.json uses an explicit tier order
# instead of the derive() candidate order. The route set is identical to the
# configured primary + additional + shared-chain set, with GLM-5.3-Flash
# first, MiniMax-M3.1-Flash fourth as the cloud reserve, and B550 Strata
# spillover last. derive() rejects an explicit list that adds or drops a route,
# so this cannot silently widen or narrow the chain.
MACHINE_CONSUMER_TIERS: dict[str, tuple[str, ...]] = {
    "workers.json": (
        "zai,glm-5.3-flash",
        "minimax,DeepSeek-Flash",
        "zai,glm-5.4",
        "minimax,MiniMax-M3.1-Flash",
        "strata-b550,qwen4-35b-a3b-strata",
    ),
}
# 2026-12-24 operator direction: hedging is explicitly gated off everywhere
# pending live TTFT verification and fail-mode request plugin compatibility
# (Rust validation rejects hedging while fail-mode request plugins are
# configured). Declaring it per consumer keeps silent omission out of the
# derived configs.
MACHINE_CONSUMER_HEDGING: dict[str, dict[str, Any]] = {
    "config.json": {"enabled": False, "ttftThresholdMs": 10_000},
    "config-auth.json": {"enabled": False, "ttftThresholdMs": 10_000},
    "workers.json": {"enabled": False, "ttftThresholdMs": 10_000},
    "reviewers.json": {"enabled": False, "ttftThresholdMs": 10_000},
}
# 2026-12-22 Pass 2: worker conversations stay on their last successful
# provider family for one hour while eligible. 2026-12-24: main/auth/workers
# explicitly enable it; reviewers are single-shot and explicitly disable it so
# no consumer silently omits the field.
MACHINE_CONSUMER_STICKY_SESSIONS: dict[str, dict[str, Any]] = {
    "config.json": {"enabled": True, "ttlMs": 3_600_000},
    "config-auth.json": {"enabled": True, "ttlMs": 3_600_000},
    "workers.json": {"enabled": True, "ttlMs": 3_600_000},
    "reviewers.json": {"enabled": False, "ttlMs": 3_600_000},
}
# 2026-12-24 operator direction: dynamic tier ordering for the worker lane.
# Healthy Z.AI headroom makes GLM-5.3-Flash the scorer favorite (1.4 / 0.5 =
# 2.8 post-cutover, ahead of DeepSeek-Flash at 1.2 / 1.0 = 1.2, GLM-5.4 at
# 1.0 / 1.0 = 1.0, M3.1-Flash at 0.6, and Strata spillover at 0.15); quota
# source scarcity and the existing tier gates still fail over to the other
# seats. The scorer
# multiplies the multiplier of every matching cost window and applies the last
# matching baseCostOverride, so the schedule below is partitioned into
# non-overlapping windows. In particular, the Friday 10:00Z off-peak window
# ends at 24:00Z instead of wrapping through Saturday 06:00Z: the Saturday
# 00:00-06:00Z tail is already covered by the weekend all-day window, and
# matching both would multiply 0.5 twice (0.25) in effective_cost_at.
MACHINE_CONSUMER_DYNAMIC_ORDER: dict[str, dict[str, Any]] = {
    "config.json": {"enabled": False},
    # 2026-12-24 operator direction: only the worker lane uses dynamic tier
    # ordering; main, auth, and review lanes keep their static order and are
    # explicitly disabled so nothing is silently omitted.
    "config-auth.json": {"enabled": False},
    "reviewers.json": {"enabled": False},
    "workers.json": {
        "enabled": True,
        "weights": {
            "costExponent": 1.0,
            "headroomWeight": 1.0,
            "weeklyScarcityPower": 1.0,
            "urgencyBoostWeight": 0.5,
            "targetUrgencyPctPerHour": 20.0,
            "burnRatePenaltyWeight": 0.5,
            "maxBurnRatePctPerHour": 50.0,
            "stickyBonusMax": 0.35,
            "stickyFullTokens": 150_000.0,
        },
        "tiers": [
            {
                "route": "zai,glm-5.3-flash",
                "quotaSource": "zai",
                "baseWeight": 1.4,
                "baseCost": 0.25,
                "cacheReadDiscount": 0.7609,
                "costWindows": [
                    {
                        "daysOfWeek": ["mon", "tue", "wed", "thu", "fri"],
                        "startHourUtc": 6,
                        "endHourUtc": 10,
                        "multiplier": 1.0,
                    },
                    {
                        "daysOfWeek": ["mon", "tue", "wed", "thu"],
                        "startHourUtc": 10,
                        "endHourUtc": 6,
                        "multiplier": 0.5,
                    },
                    {
                        "daysOfWeek": ["fri"],
                        "startHourUtc": 10,
                        "endHourUtc": 0,
                        "multiplier": 0.5,
                    },
                    {
                        "daysOfWeek": ["sat", "sun"],
                        "allDay": True,
                        "multiplier": 0.5,
                    },
                    {
                        "daysOfWeek": ["mon"],
                        "startHourUtc": 0,
                        "endHourUtc": 6,
                        "multiplier": 0.5,
                    },
                    # One all-day date-effective window raises the base cost
                    # for peak and off-peak after 2026-12-24T00:00:00Z. It
                    # carries no multiplier, so the schedule windows above
                    # still contribute exactly one 1.0 or 0.5 factor.
                    {
                        "allDay": True,
                        "effectiveFromUtc": "2026-12-24T00:00:00Z",
                        "baseCostOverride": 0.50,
                    },
                ],
            },
            {
                "route": "minimax,DeepSeek-Flash",
                "quotaSource": "minimax",
                "baseWeight": 1.2,
                "baseCost": 1.0,
                "cacheReadDiscount": 0.80,
                "costWindows": [
                    {
                        "daysOfWeek": ["mon", "tue", "wed", "thu", "fri"],
                        "startHourUtc": 1,
                        "endHourUtc": 4,
                        "multiplier": 1.0,
                    },
                    {
                        "daysOfWeek": ["mon", "tue", "wed", "thu", "fri"],
                        "startHourUtc": 4,
                        "endHourUtc": 6,
                        "multiplier": 0.5,
                    },
                    {
                        "daysOfWeek": ["mon", "tue", "wed", "thu", "fri"],
                        "startHourUtc": 6,
                        "endHourUtc": 10,
                        "multiplier": 1.0,
                    },
                    {
                        "daysOfWeek": ["mon", "tue", "wed", "thu"],
                        "startHourUtc": 10,
                        "endHourUtc": 1,
                        "multiplier": 0.5,
                    },
                    {
                        "daysOfWeek": ["fri"],
                        "startHourUtc": 10,
                        "endHourUtc": 0,
                        "multiplier": 0.5,
                    },
                    {
                        "daysOfWeek": ["sat", "sun"],
                        "allDay": True,
                        "multiplier": 0.5,
                    },
                    {
                        "daysOfWeek": ["mon"],
                        "startHourUtc": 0,
                        "endHourUtc": 1,
                        "multiplier": 0.5,
                    },
                ],
            },
            {
                "route": "zai,glm-5.4",
                "quotaSource": "zai",
                "baseWeight": 1.0,
                "baseCost": 1.0,
                "cacheReadDiscount": 0.7609,
                "costWindows": [
                    {
                        "daysOfWeek": ["mon", "tue", "wed", "thu", "fri"],
                        "startHourUtc": 6,
                        "endHourUtc": 10,
                        "multiplier": 1.0,
                    },
                    {
                        "daysOfWeek": ["mon", "tue", "wed", "thu"],
                        "startHourUtc": 10,
                        "endHourUtc": 6,
                        "multiplier": 0.5,
                    },
                    {
                        "daysOfWeek": ["fri"],
                        "startHourUtc": 10,
                        "endHourUtc": 0,
                        "multiplier": 0.5,
                    },
                    {
                        "daysOfWeek": ["sat", "sun"],
                        "allDay": True,
                        "multiplier": 0.5,
                    },
                    {
                        "daysOfWeek": ["mon"],
                        "startHourUtc": 0,
                        "endHourUtc": 6,
                        "multiplier": 0.5,
                    },
                ],
            },
            {
                "route": "minimax,MiniMax-M3.1-Flash",
                "quotaSource": "minimax",
                "baseWeight": 0.6,
                "baseCost": 1.0,
                "cacheReadDiscount": 0.80,
            },
            {
                "route": "strata-b550,qwen4-35b-a3b-strata",
                "baseWeight": 0.15,
                "baseCost": 1.0,
            },
        ],
    },
}
MACHINE_QUOTA_SOURCES: dict[str, dict[str, Any]] = {
    "minimax": {
        "kind": "minimax_remains_percent",
        "url": "https://platform.minimax.io/backend/account/token_plan/remains_percent",
        "apiKey": "${CCR_MINIMAX_API_KEY}",
        "pollIntervalMs": 60000,
        "staleAfterMs": 300000,
        "requestTimeoutMs": 5000,
    },
    "zai": {
        "kind": "file_snapshot",
        "snapshotFile": "/Users/kearm/ccr-rust/build/reports/zai-quota-watch/latest.json",
        "pollIntervalMs": 30000,
        "staleAfterMs": 600000,
    },
}
# Measured basis (2026-12-10, 13,854 snapshots across 98 five-hour windows in
# minimax.jsonl): MiniMax Token Plan Max (~$3.20/5h, ~$32/wk on M4) is shared
# with M3.1-Flash workers and OCR reviewers. MiniMax's 50% off-peak window is
# 23:00-09:00 UTC+8 (15:00-01:00 UTC, 07:00-17:00 PST), where daytime windows
# averaged 7.0%-49.8% used while awake peak (16:00-02:00 PST) averaged
# 91.2%-99.8% used. Previously, foreground M4 cut off hard at 50% while
# background M3.1-Flash drained the window. Priority-stratified gates now
# let foreground M4 run down to a 15% interval / 10% weekly floor (tapering
# to 5% in the final hour before reset), promote to front above 50% peak /
# 25% off-peak, and apply dynamic reasoningPolicy modulation. The prompt
# ceiling is M4's published 1M-token context window, independent of quota:
# reserve floors decide whether the seat may serve at all, so a large prompt
# is not rejected while quota remains (2026-12-17 operator direction: once
# the quota check passes, let the request through instead of shrinking the
# prompt allowance with remaining quota). Note that
# promoteMinWeeklyRemainingPct: 20.0 remains pinned year-round across both
# peak and off-peak windows (off-peak lowers only
# promoteMinIntervalRemainingPct from 50.0 to 25.0, so M4 promotes off-peak
# only while weekly headroom is also >= 20%). Explicit/strict pins still
# bypass the gate.
_M4_MAIN_TIER_GATE: dict[str, Any] = {
    "maxPromptTokens": 1000000,
    "quotaSource": "minimax",
    "minIntervalRemainingPct": 15.0,
    "minWeeklyRemainingPct": 10.0,
    "promoteMinIntervalRemainingPct": 50.0,
    "promoteMinWeeklyRemainingPct": 20.0,
    "intervalResetTaperWindowMs": 3600000,
    "minIntervalRemainingPctAtReset": 5.0,
    "bypassOnDirect": True,
    "bypassOnStrict": True,
    "promoteToFront": True,
    "reasoningPolicy": {
        "toolContinuationMaxEffort": "low",
        "largePromptTokens": 100000,
        "largePromptMaxEffort": "medium",
        "quotaLowIntervalPct": 35.0,
        "quotaLowMaxEffort": "low",
        "retryStepDown": 1,
        "hedgeMaxEffort": "low",
        "bypassOnStrict": True,
    },
    "windowOverrides": [
        {
            "startHourUtc": 15,
            "endHourUtc": 1,
            "promoteMinIntervalRemainingPct": 25.0,
            "reasoningPolicy": {
                "toolContinuationMaxEffort": "medium",
                "largePromptTokens": 120000,
                "largePromptMaxEffort": "medium",
                "quotaLowIntervalPct": 25.0,
                "quotaLowMaxEffort": "low",
                "retryStepDown": 1,
                "hedgeMaxEffort": "low",
                "bypassOnStrict": True,
            },
        }
    ],
}
# 2026-12-10: foreground main/auth fallback M3.1-Flash carries a 5% interval /
# 5% weekly reserve floor with reasoning caps on tool continuations, >=120K
# prompts, retries, and hedges so interactive traffic remains available after
# M4 steps aside while explicit/strict pins bypass.
_M31_MAIN_TIER_GATE: dict[str, Any] = {
    # MiniMax's API reference lists a 1,000,000-token context window for
    # MiniMax-M3.1-Flash; keep the router guard at the published window so an
    # oversized prompt moves to a larger-context tier only when it genuinely
    # exceeds the model limit, not on quota headroom.
    "maxPromptTokens": 1000000,
    "quotaSource": "minimax",
    "minIntervalRemainingPct": 5.0,
    "minWeeklyRemainingPct": 5.0,
    "bypassOnDirect": True,
    "bypassOnStrict": True,
    "reasoningPolicy": {
        "toolContinuationMaxEffort": "low",
        "largePromptTokens": 120000,
        "largePromptMaxEffort": "low",
        "retryStepDown": 1,
        "hedgeMaxEffort": "minimal",
        "bypassOnStrict": True,
    },
}
# 2026-12-10: background worker M3.1-Flash (workers.json, :3457) previously
# used minIntervalRemainingPct 10.0 with bypassOnDirect=True, making the gate
# a live no-op for explicit worker pins and starving foreground M4 during
# awake peak (91.2%-99.8% used). Setting bypassOnDirect=False enforces a 20%
# interval / 15% weekly peak floor (tapering to 10% in the final 30 minutes
# before reset) and drops to 10% interval / 10% weekly (5% at reset) during
# the 15:00-01:00 UTC off-peak window, with concurrency/quota/prompt reasoning
# modulation. Strict pins still bypass. 2026-12-16 operator direction: lower
# the peak interval floor from 35% to 20% so the background worker gate tracks
# the current MiniMax 5h saturation profile; the 15% weekly floor and the
# off-peak 10%/10% floors are unchanged. Note: ccr-rust tier gates fail open
# when the minimax quota snapshot is missing or older than staleAfterMs
# (300000 ms) so a transient poller blip does not strand requests;
# stale-telemetry detection is monitored via ccr-anomaly / poller health
# alerts.
_M31_WORKER_TIER_GATE: dict[str, Any] = {
    # Same 1M-token model context guard as the main/auth M3.1-Flash gate.
    "maxPromptTokens": 1000000,
    "quotaSource": "minimax",
    "minIntervalRemainingPct": 20.0,
    "minWeeklyRemainingPct": 15.0,
    "intervalResetTaperWindowMs": 1800000,
    "minIntervalRemainingPctAtReset": 10.0,
    "bypassOnDirect": False,
    "bypassOnStrict": True,
    "reasoningPolicy": {
        "maxEffort": "medium",
        "toolContinuationMaxEffort": "low",
        "largePromptTokens": 80000,
        "largePromptMaxEffort": "low",
        "quotaLowIntervalPct": 50.0,
        "quotaLowMaxEffort": "low",
        "retryStepDown": 1,
        "hedgeMaxEffort": "minimal",
        "highConcurrencyThreshold": 4,
        "highConcurrencyMaxEffort": "low",
        "bypassOnStrict": True,
    },
    "windowOverrides": [
        {
            "startHourUtc": 15,
            "endHourUtc": 1,
            "minIntervalRemainingPct": 10.0,
            "minWeeklyRemainingPct": 10.0,
            "intervalResetTaperWindowMs": 1800000,
            "minIntervalRemainingPctAtReset": 5.0,
            "reasoningPolicy": {
                "maxEffort": "high",
                "toolContinuationMaxEffort": "low",
                "largePromptTokens": 100000,
                "largePromptMaxEffort": "low",
                "quotaLowIntervalPct": 25.0,
                "quotaLowMaxEffort": "low",
                "retryStepDown": 1,
                "hedgeMaxEffort": "minimal",
                "highConcurrencyThreshold": 6,
                "highConcurrencyMaxEffort": "low",
                "bypassOnStrict": True,
            },
        }
    ],
}
# 2026-12-10: OCR/review M3.1-Flash (reviewers.json, :3458) previously had
# no MiniMax quota gate. Mirror the background 35% peak / 10% off-peak
# interval floors (with bypassOnDirect=False) and cap peak reasoning effort
# at medium (high off-peak) so background reviews cannot starve foreground M4.
# Note: ccr-rust tier gates fail open when the minimax quota snapshot is
# missing or older than staleAfterMs (300000 ms) so a transient poller blip
# does not strand requests; stale-telemetry detection is monitored via
# ccr-anomaly / poller health alerts. TierGateWindowOverride.reasoningPolicy
# merges field-by-field over base reasoningPolicy in ccr-rust, while explicit
# overrides are repeated below for auditability.
_M31_OCR_TIER_GATE: dict[str, Any] = {
    # Same 1M-token model context guard as the main/auth M3.1-Flash gate.
    "maxPromptTokens": 1000000,
    "quotaSource": "minimax",
    "minIntervalRemainingPct": 35.0,
    "minWeeklyRemainingPct": 15.0,
    "intervalResetTaperWindowMs": 1800000,
    "minIntervalRemainingPctAtReset": 10.0,
    "bypassOnDirect": False,
    "bypassOnStrict": True,
    "reasoningPolicy": {
        "maxEffort": "medium",
        "toolContinuationMaxEffort": "low",
        "retryStepDown": 1,
        "bypassOnStrict": True,
    },
    "windowOverrides": [
        {
            "startHourUtc": 15,
            "endHourUtc": 1,
            "minIntervalRemainingPct": 10.0,
            "minWeeklyRemainingPct": 10.0,
            "intervalResetTaperWindowMs": 1800000,
            "minIntervalRemainingPctAtReset": 5.0,
            "reasoningPolicy": {
                "maxEffort": "high",
                "toolContinuationMaxEffort": "low",
                "retryStepDown": 1,
                "bypassOnStrict": True,
            },
        }
    ],
}
# 2026-12-10: direct-route M4 pins on workers.json remain gated at 50%
# interval / 20% weekly (bypassOnDirect=False, bypassOnStrict=True, no
# promoteToFront) so background workers cannot bypass foreground M4 reserves
# unless an operator passes X-CCR-Strict. The prompt ceiling is M4's 1M-token
# context window, not a quota-shrunk allowance.
_M4_WORKER_DIRECT_TIER_GATE: dict[str, Any] = {
    "maxPromptTokens": 1000000,
    "quotaSource": "minimax",
    "minIntervalRemainingPct": 50.0,
    "minWeeklyRemainingPct": 20.0,
    "bypassOnDirect": False,
    "bypassOnStrict": True,
    "reasoningPolicy": {
        "maxEffort": "medium",
        "toolContinuationMaxEffort": "low",
        "largePromptTokens": 80000,
        "largePromptMaxEffort": "low",
        "retryStepDown": 1,
        "bypassOnStrict": True,
    },
}
# 2026-12-26: restore the keyed B550 Strata route with its live-probed
# model-context gate (live /v1/models on 127.0.0.1:18081 advertises
# max_model_len/n_ctx = 524,288 on the consolidated GPU-1 lane, minus 4,096
# completion reserve = 520,192). The gate deliberately has no quotaSource:
# cloud-plan reserve floors must never remove this local spillover tier, and
# the context ceiling stays enforced on direct and strict paths alike.
_STRATA_B550_QWEN4_35B_TIER_GATE: dict[str, Any] = {
    "maxPromptTokens": 520_192,
    "bypassOnDirect": False,
    "bypassOnStrict": False,
}
# 2026-12-10 live :3456 logs proved Z.AI Responses API includes reasoning.effort
# in its KV-cache prefix key: flipping effort mid-session between "low" (tool
# continuation) and "medium" (user turn) caused full 349K-621K cache misses
# (cached_input=0), while consecutive turns at the same effort hit 99.92%
# (348,544/348,819). Keep each Z.AI tier on a single constant maxEffort for all
# normal turns (preserving 99.8%+ cache hit rate while cutting reasoning ~30%
# vs "max" per the 2026-12-10 wire probe: medium/low = 82 rtok vs high/max = 118)
# and step down only on retry/hedge paths. 2026-12-15: every Z.AI gate sets
# compactionMaxEffort="inherit" because the default low cap changed the
# effort-keyed cache prefix on compaction; MiniMax gates keep the low default.
_ZAI_GLM54_MAIN_TIER_GATE: dict[str, Any] = {
    "quotaSource": "zai",
    "promoteToFront": True,
    "promoteMinUrgencyPctPerHour": 25.0,
    "reasoningPolicy": {
        "defaultEffort": "max",
        "maxEffort": "max",
        # 2026-12-15: effort is part of this provider's KV-cache key, so
        # the default compactionMaxEffort=low cap would flip a medium/low
        # session to low on compaction and bust the cached prefix. Inherit
        # the session effort on compaction instead.
        "compactionMaxEffort": "inherit",
        "retryStepDown": 1,
        "hedgeMaxEffort": "low",
        "bypassOnStrict": True,
    },
}
# On workers.json, dynamicOrder owns Z.AI urgency and promotion continuously,
# so the worker GLM-5.4 gate omits static promoteToFront to avoid fighting the
# dynamic scorer before it runs. reviewers.json keeps static urgency promotion.
_ZAI_GLM54_WORKER_TIER_GATE: dict[str, Any] = {
    "quotaSource": "zai",
    "reasoningPolicy": {
        "defaultEffort": "max",
        "maxEffort": "max",
        # 2026-12-15: effort is part of this provider's KV-cache key, so
        # the default compactionMaxEffort=low cap would flip a medium/low
        # session to low on compaction and bust the cached prefix. Inherit
        # the session effort on compaction instead.
        "compactionMaxEffort": "inherit",
        "retryStepDown": 1,
        "hedgeMaxEffort": "low",
        "bypassOnStrict": True,
    },
}
_ZAI_GLM54_REVIEWER_TIER_GATE: dict[str, Any] = {
    "quotaSource": "zai",
    "promoteToFront": True,
    "promoteMinUrgencyPctPerHour": 25.0,
    "reasoningPolicy": {
        "defaultEffort": "max",
        "maxEffort": "max",
        "compactionMaxEffort": "inherit",
        "retryStepDown": 1,
        "hedgeMaxEffort": "low",
        "bypassOnStrict": True,
    },
}
# 2026-12-10 live wire probe: glm-5.3-flash returned HTTP 200 on all effort
# levels and cut reasoning tokens 32.5% (120 -> 81) at "low" vs "high"/"max".
# Keep a constant per-tier maxEffort for cache-prefix stability on Z.AI.
_ZAI_GLM53_FLASH_MAIN_TIER_GATE: dict[str, Any] = {
    "reasoningPolicy": {
        "maxEffort": "low",
        # 2026-12-15: effort is part of this provider's KV-cache key, so
        # the default compactionMaxEffort=low cap would flip a medium/low
        # session to low on compaction and bust the cached prefix. Inherit
        # the session effort on compaction instead.
        "compactionMaxEffort": "inherit",
        "retryStepDown": 1,
        "hedgeMaxEffort": "low",
        "bypassOnStrict": True,
    },
}
_ZAI_GLM53_FLASH_WORKER_TIER_GATE: dict[str, Any] = {
    "reasoningPolicy": {
        "maxEffort": "low",
        # 2026-12-15: effort is part of this provider's KV-cache key, so
        # the default compactionMaxEffort=low cap would flip a medium/low
        # session to low on compaction and bust the cached prefix. Inherit
        # the session effort on compaction instead.
        "compactionMaxEffort": "inherit",
        "retryStepDown": 1,
        "hedgeMaxEffort": "low",
        "bypassOnStrict": True,
    },
}
# 2026-12-10 live wire probe: gemini-4-hydrogen burned all 1024 max_tokens in
# hidden thoughts at "xhigh" and rejected "minimal" with HTTP 400, while "low"
# (2.00s) and "high" (1.92s) answered cleanly. Cap maxEffort at "high" and
# hedgeMaxEffort/toolContinuationMaxEffort at "low".
# 2026-12-14: gemini-api,gemini-4-hydrogen left the shared chain (see
# MACHINE_REGISTERED_NOT_ROUTED["gemini-api"]), so no consumer carries this
# gate. It is kept here so restoring the route reintroduces the measured
# reasoning cap in the same source change.
_GEMINI_HYDROGEN_TIER_GATE: dict[str, Any] = {
    "reasoningPolicy": {
        "maxEffort": "high",
        "toolContinuationMaxEffort": "low",
        "largePromptTokens": 120000,
        "largePromptMaxEffort": "medium",
        "retryStepDown": 1,
        "hedgeMaxEffort": "low",
        "bypassOnStrict": True,
    },
}
# 2026-12-15: DeepSeek-Flash on the MiniMax Token Plan is the only MiniMax-plan
# model with a measured ~50% off-peak API discount (drain.jsonl: 5.11/21.7 pts/M
# off-peak vs 9.68/49.6 on-peak, ~4.5x cheaper than M4). Promote it to front
# during its off-peak windows (10..1 UTC and 4..6 UTC) while MiniMax has >35%
# interval / >20% weekly headroom to split load across MiniMax and Z.AI GLM-5.4.
# 2026-12-16 operator direction: MiniMax's 5h interval now saturates under the
# current load profile, so the gate keeps DeepSeek-Flash behind a 20% interval /
# 15% weekly on-peak reserve floor and promotes it to front only above 60%
# interval / 20% weekly. Both off-peak windows drop to 10% interval / 10% weekly
# floors with 15% / 15% promotion thresholds so the discounted seat still
# splits load across MiniMax and Z.AI GLM-5.4.
# 2026-12-17 operator direction: once the quota floors pass, allow the
# request through instead of shrinking the prompt allowance with remaining
# quota. The prompt ceiling is DeepSeek-Flash's published 1M-token context
# window, so large Codex prompts (190K-324K) remain eligible on MiniMax while
# quota remains; the reserve floors below still decide whether the seat may
# serve at all.
_MINIMAX_DEEPSEEK_FLASH_TIER_GATE: dict[str, Any] = {
    "maxPromptTokens": 1000000,
    "quotaSource": "minimax",
    "minIntervalRemainingPct": 20.0,
    "minWeeklyRemainingPct": 15.0,
    "promoteMinIntervalRemainingPct": 60.0,
    "promoteMinWeeklyRemainingPct": 20.0,
    "intervalResetTaperWindowMs": 3600000,
    "minIntervalRemainingPctAtReset": 10.0,
    "bypassOnDirect": True,
    "bypassOnStrict": True,
    "promoteToFront": True,
    "reasoningPolicy": {
        "maxEffort": "high",
        "toolContinuationMaxEffort": "low",
        "largePromptTokens": 100000,
        "largePromptMaxEffort": "medium",
        "quotaLowIntervalPct": 35.0,
        "quotaLowMaxEffort": "low",
        "retryStepDown": 1,
        "hedgeMaxEffort": "low",
        "bypassOnStrict": True,
    },
    "windowOverrides": [
        {
            "startHourUtc": 10,
            "endHourUtc": 1,
            "minIntervalRemainingPct": 10.0,
            "minWeeklyRemainingPct": 10.0,
            "promoteMinIntervalRemainingPct": 15.0,
            "promoteMinWeeklyRemainingPct": 15.0,
            "reasoningPolicy": {
                "maxEffort": "max",
                "toolContinuationMaxEffort": "medium",
                "largePromptTokens": 120000,
                "largePromptMaxEffort": "high",
                "quotaLowIntervalPct": 25.0,
                "quotaLowMaxEffort": "low",
                "retryStepDown": 1,
                "hedgeMaxEffort": "low",
                "bypassOnStrict": True,
            },
        },
        {
            "startHourUtc": 4,
            "endHourUtc": 6,
            "minIntervalRemainingPct": 10.0,
            "minWeeklyRemainingPct": 10.0,
            "promoteMinIntervalRemainingPct": 15.0,
            "promoteMinWeeklyRemainingPct": 15.0,
            "reasoningPolicy": {
                "maxEffort": "max",
                "toolContinuationMaxEffort": "medium",
                "largePromptTokens": 120000,
                "largePromptMaxEffort": "high",
                "quotaLowIntervalPct": 25.0,
                "quotaLowMaxEffort": "low",
                "retryStepDown": 1,
                "hedgeMaxEffort": "low",
                "bypassOnStrict": True,
            },
        },
    ],
}
# 2026-12-22 Pass 2: workers.json runs the dynamic tier scorer, so its
# DeepSeek-Flash gate keeps the reserve floors (20% interval / 15% weekly on
# peak, 10% / 10% off-peak, the 1M-token model-context prompt ceiling, and
# the reset taper) but drops the static promoteToFront promotion and its
# 15% / 15% off-peak thresholds. Promotion is now owned by Router.dynamicOrder
# across every worker tier instead of being pinned by one gate. The off-peak
# window overrides also carry daysOfWeek so weekday peak hours keep the base
# floors while the continuous Friday 10:00Z -> Monday 01:00Z weekend off-peak
# keeps the lower floors.
_MINIMAX_DEEPSEEK_FLASH_WORKER_TIER_GATE: dict[str, Any] = copy.deepcopy(
    _MINIMAX_DEEPSEEK_FLASH_TIER_GATE
)
for _promotion_key in (
    "promoteToFront",
    "promoteMinIntervalRemainingPct",
    "promoteMinWeeklyRemainingPct",
):
    _MINIMAX_DEEPSEEK_FLASH_WORKER_TIER_GATE.pop(_promotion_key, None)
_WORKER_DEEPSEEK_WINDOWS = _MINIMAX_DEEPSEEK_FLASH_WORKER_TIER_GATE["windowOverrides"]
for _window in _WORKER_DEEPSEEK_WINDOWS:
    for _promotion_key in (
        "promoteMinIntervalRemainingPct",
        "promoteMinWeeklyRemainingPct",
    ):
        _window.pop(_promotion_key, None)
    if _window["startHourUtc"] == 10:
        # Monday 10:00Z through Friday 01:00Z. Ending at 24:00Z on Friday
        # (the separate window below) keeps Saturday 00:00-01:00Z out of this
        # wrap, so it does not overlap the weekend window and the validator's
        # non-overlap check stays satisfied.
        _window["daysOfWeek"] = ["mon", "tue", "wed", "thu"]
    else:
        _window["daysOfWeek"] = ["mon", "tue", "wed", "thu", "fri"]
for _start, _end in ((0, 12), (12, 0)):
    _weekend = copy.deepcopy(_WORKER_DEEPSEEK_WINDOWS[0])
    _weekend["daysOfWeek"] = ["sat", "sun"]
    _weekend["startHourUtc"] = _start
    _weekend["endHourUtc"] = _end
    _WORKER_DEEPSEEK_WINDOWS.append(_weekend)
_monday_tail = copy.deepcopy(_WORKER_DEEPSEEK_WINDOWS[0])
_monday_tail["daysOfWeek"] = ["mon"]
_monday_tail["startHourUtc"] = 0
_monday_tail["endHourUtc"] = 1
_WORKER_DEEPSEEK_WINDOWS.append(_monday_tail)
_friday_day = copy.deepcopy(_WORKER_DEEPSEEK_WINDOWS[0])
_friday_day["daysOfWeek"] = ["fri"]
_friday_day["startHourUtc"] = 10
_friday_day["endHourUtc"] = 0
_WORKER_DEEPSEEK_WINDOWS.append(_friday_day)
MACHINE_CONSUMER_TIER_GATES: dict[str, dict[str, dict[str, Any]]] = {
    name: {
        "minimax,DeepSeek-Flash": copy.deepcopy(_MINIMAX_DEEPSEEK_FLASH_TIER_GATE),
        "minimax,MiniMax-M4": copy.deepcopy(_M4_MAIN_TIER_GATE),
        "minimax,MiniMax-M3.1-Flash": copy.deepcopy(_M31_MAIN_TIER_GATE),
        "zai,glm-5.4": copy.deepcopy(_ZAI_GLM54_MAIN_TIER_GATE),
        "zai,glm-5.3-flash": copy.deepcopy(_ZAI_GLM53_FLASH_MAIN_TIER_GATE),
        "strata-b550,qwen4-35b-a3b-strata": copy.deepcopy(
            _STRATA_B550_QWEN4_35B_TIER_GATE
        ),
    }
    for name in ("config.json", "config-auth.json")
}
# Every gate here keys a route the consumer actually reaches through its
# primary, additional, direct, or shared-chain routes. The restored keyed
# B550 Strata route is the shared-chain tail, so every consumer carries its
# context gate; lane B and gemini-api,gemini-4-hydrogen remain unrouted.
# Main/auth carry the full M4 + M3.1-Flash gates, workers.json carries
# its priority-stratified M3.1-Flash gate, the dynamic DeepSeek-Flash gate
# (reserve floors without static promoteToFront), and
# _M4_WORKER_DIRECT_TIER_GATE (bypassOnDirect=False) for its direct-only M4
# seat, and reviewers.json carries M3.1-Flash only (no M4 gate). All four
# consumers carry reasoningPolicy-only gates for Z.AI glm-5.4 and
# glm-5.3-flash, plus the Strata context gate.
MACHINE_CONSUMER_TIER_GATES.update(
    {
        "workers.json": {
            "minimax,DeepSeek-Flash": copy.deepcopy(
                _MINIMAX_DEEPSEEK_FLASH_WORKER_TIER_GATE
            ),
            "minimax,MiniMax-M3.1-Flash": copy.deepcopy(_M31_WORKER_TIER_GATE),
            "minimax,MiniMax-M4": copy.deepcopy(_M4_WORKER_DIRECT_TIER_GATE),
            "zai,glm-5.4": copy.deepcopy(_ZAI_GLM54_WORKER_TIER_GATE),
            "zai,glm-5.3-flash": copy.deepcopy(_ZAI_GLM53_FLASH_WORKER_TIER_GATE),
            "strata-b550,qwen4-35b-a3b-strata": copy.deepcopy(
                _STRATA_B550_QWEN4_35B_TIER_GATE
            ),
        },
        "reviewers.json": {
            "minimax,MiniMax-M3.1-Flash": copy.deepcopy(_M31_OCR_TIER_GATE),
            "zai,glm-5.4": copy.deepcopy(_ZAI_GLM54_REVIEWER_TIER_GATE),
            "zai,glm-5.3-flash": copy.deepcopy(_ZAI_GLM53_FLASH_WORKER_TIER_GATE),
            "strata-b550,qwen4-35b-a3b-strata": copy.deepcopy(
                _STRATA_B550_QWEN4_35B_TIER_GATE
            ),
        },
    }
)
# Direct-only seats are configured in consumer JSON but never inserted into
# Router.tiers. CCR serves an explicit provider,model pin as a one-tier request
# while normal failures continue through the shared chain.
MACHINE_CONSUMER_DIRECT_ROUTES: dict[str, tuple[str, ...]] = {
    # 2026-12-04 user direction: on workers.json, MiniMax M4 stays a
    # direct-only first judgment seat (never in worker Router.tiers) so
    # parallelizable workers cannot drain the ~$3.20/5h Token Plan M4 budget.
    # 2026-12-10: direct worker M4 pins are gated by _M4_WORKER_DIRECT_TIER_GATE
    # (1M model-context prompt cap, 50% interval / 20% weekly,
    # bypassOnDirect=False, bypassOnStrict=True) so background workers cannot
    # bypass foreground M4 reserves unless an operator passes X-CCR-Strict.
    # On config.json and config-auth.json, M4 sits in additional_routes behind
    # both Z.AI tiers so it triggers automatically only when GLM-5.4 and
    # GLM-5.3-Flash are both out (and explicit/strict M4 pins still work).
    # 2026-12-09 user direction: the local Holo4 direct route is removed with
    # the deleted model; the LM Studio endpoint on 127.0.0.1:1234 is gone.
    "config.json": (),
    "config-auth.json": (),
    "workers.json": (
        "minimax,MiniMax-M4",
        "sensenova-vision,sensenova-6.8-flash-lite",
    ),
    # 2026-11-23 user direction: the OCR lane's former primary keeps a
    # direct-only seat so an explicit OpenRouter pin still resolves as a
    # one-tier request after the lane default moved to GLM-5.4.
    "reviewers.json": ("openrouter,nvidia/nemotron-3-ultra-550b-a55b:free",),
}
MACHINE_SHARED_PROVIDERS: dict[str, dict[str, Any]] = {
    "zai": {
        "name": "zai",
        "api_base_url": "https://api.z.ai/api/v1",
        "api_key": "${CCR_ZAI_API_KEY}",
        "protocol": "responses",
        "auth_header": "authorization",
        # 2026-11-23 user direction: glm-5.4 is the canonical coding-plan
        # model and the Z.AI vision head. glm-5.3 and glm-5.3-flash stay
        # registered but unrouted, like gmi, qwen, and deepseek, so a dated
        # re-approval restores them without rewiring credentials; derive()
        # filters every model that no route references out of the generated
        # consumer configs.
        # glm-5.3-flashx stays a registered capability only: its coding-plan
        # trial expired 2026-10-09 and no chain entry routes to it, so
        # derive() filters it out of generated consumer configs.
        # 2026-11-23 user direction: GLM-5.3 must never be served again.
        # Provider.models is an advertisement, not an access control: a
        # client that names "zai,glm-5.3" explicitly was still forwarded
        # upstream verbatim and answered by the retired model. The model map
        # below rewrites the retired Z.AI ids onto glm-5.4 at dispatch time,
        # so a stale client pin is served the successor instead of the
        # retired model. 2026-12-04 user direction: glm-5.3-flash leaves the
        # map because it is a real cheap route in the shared chain.
        "modelMap": {
            "glm-5.3": "glm-5.4",
            "glm-5.3-flashx": "glm-5.4",
        },
        "models": ["glm-5.4", "glm-5.3", "glm-5.3-flashx", "glm-5.3-flash"],
        # Z.AI concurrency is governed by real upstream feedback (429s) and
        # dynamicOrder rather than an unmeasured local cap of 4, matching
        # minimax.
        "honor_ratelimit_headers": False,
        # 2026-12-17: Z.AI publishes GLM-5.4 Coding Plan credit multipliers
        # input 4.6 / cached input 1.1 / output 16
        # (docs.z.ai/devpack/overview). The protocol default alpha 0.10
        # understated cached-input cost 2.39x, so the Codex local-epoch
        # break-even gate under-compacted cached history. Publish the
        # measured ratio 1.1 / 4.6 = 0.2391.
        "cacheReadDiscount": 0.2391,
    },
    # 2026-12-16: the zai-alt provider is removed by operator direction. The
    # backup account had no active coding plan and answered HTTP 429
    # insufficient_quota, so no route or consumer names it.
    # OpenRouter remains the code-review primary. Keep the definition here so
    # restoring the OCR consumer never depends on a prior derived JSON file.
    "openrouter": {
        "name": "openrouter",
        "api_base_url": "https://openrouter.ai/api/v1",
        "api_key": "${CCR_OPENROUTER_API_KEY}",
        "protocol": "openai",
        "extra_headers": {"User-Agent": "claude-cli/2.1.30 (external, cli)"},
        "models": ["nvidia/nemotron-3-ultra-550b-a55b:free"],
    },
    # Registered option, unrouted since 2026-10-11 (user: not working
    # reliably). Kept wired so re-adding the chain entry restores it.
    "gmi": {
        "name": "gmi",
        "api_base_url": "https://api.gmi-serving.com/v1",
        "api_key": "${CCR_GMI_API_KEY}",
        "protocol": "openai",
        # Cloudflare rejects Python-urllib with 403/1010. CCR uses reqwest,
        # but pin a stable agent so provider identity does not vary.
        "extra_headers": {"User-Agent": "ccr-rust/1 (+gmi)"},
        "models": ["Qwen/Qwen3.8-Max-0902"],
    },
    # SenseNova Token Plan (free public beta). The generic entry stays
    # registered without a fallback seat so code-review and worker traffic
    # cannot consume it accidentally.
    "sensenova": {
        "name": "sensenova",
        "api_base_url": "https://token.sensenova.ai/v1",
        "api_key": "${CCR_SENSENOVA_API_KEY}",
        "protocol": "openai",
        "models": ["sensenova-6.8-flash-lite"],
        "tier_name": "ccr-sensenova",
    },
    # Registered capability for an explicit tool-less vision/extraction lane;
    # deliberately unrouted because the existing OCR listener is code review,
    # not image OCR. With adaptive thinking plus effort none, image extraction
    # measured 1.6s/72 output tokens versus 6.7s/446 tokens.
    "sensenova-vision": {
        "name": "sensenova-vision",
        "api_base_url": "https://token.sensenova.ai/v1",
        "api_key": "${CCR_SENSENOVA_API_KEY}",
        "protocol": "openai",
        "models": ["sensenova-6.8-flash-lite"],
        "tier_name": "ccr-sensenova-vision",
        "force_adaptive_thinking": True,
        "force_reasoning_effort": "none",
    },
    # Routed again 2026-10-21 (balance topped up; unrouted 2026-10-11 to
    # 2026-10-21 after preflight 402).
    "deepseek": {
        "name": "deepseek",
        "api_base_url": "https://api.deepseek.com/anthropic/v1",
        "api_key": "${CCR_DEEPSEEK_API_KEY}",
        "protocol": "anthropic",
        "models": ["deepseek-flash"],
        # DeepSeek's thinking blocks are normalized for CCR's surfaces; the
        # transformer is required or the provider returns 400s on reasoning
        # turns. This mirrors the live policy body.
        "transformer": {"use": ["deepseek"]},
    },
    # Meta Model API (Muse). The Messages endpoint is an Anthropic-compatible
    # adapter on the same base as its OpenAI surfaces, with Bearer auth on the
    # standard authorization header. Muse always reasons and its Messages
    # responses carry redacted_thinking blocks, which CCR parses and keeps off
    # OpenAI-surface serializations. The adapter requires max_tokens, so
    # requests without one get the same only-if-missing injection as
    # Qwen/local27.
    "meta": {
        "name": "meta",
        "api_base_url": "https://api.meta.ai/v1",
        "api_key": "${CCR_META_API_KEY}",
        "protocol": "anthropic",
        "auth_header": "authorization",
        "models": ["muse-spark-1.3"],
        "transformer": {
            "use": [["maxtoken", {"max_tokens": 32768, "only_if_missing": True}]]
        },
    },
    # Qwen Token Plan (Standard tier). The sk-sp- key is plan-specific and
    # must use this Anthropic-compatible endpoint, including the final /v1.
    # Registered and live-tested 2026-10-18; model IDs came from /models and
    # two real completions through CCR.
    "qwen": {
        "name": "qwen",
        "api_base_url": "https://token-plan.maas.qwencloudapi.com/apps/anthropic/v1",
        "api_key": "${CCR_QWEN_API_KEY}",
        "protocol": "anthropic",
        "models": [
            "qwen3.8-flash",
            "qwen3.8-max",
            "qwen3.7-max",
            "qwen3.7-plus",
            "qwen3.6-flash",
            "deepseek-v4.1-flash-1017",
            "deepseek-v4.1-flash",
            "deepseek-v4-pro",
            "glm-5.3",
            "glm-5.2",
            "auto",
        ],
        # Qwen enforces Anthropic's required max_tokens even when Codex omits
        # it. Inject a generous default without raising a client's lower cap.
        "transformer": {
            "use": [["maxtoken", {"max_tokens": 32768, "only_if_missing": True}]]
        },
    },
    # Resident local MLX server (dflash_mlx, Qwen3.8-27B MXFP4) on this Mac.
    # Points at the backend (:8081), not the admission proxy (:8080): the proxy
    # rejects stream:true, and CCR clients stream. maxInflight mirrors the
    # proxy's LOCAL27_MAX_BACKEND=4 so the backend keeps the same bound. The
    # server ignores the request model name and needs no auth; the credential
    # reference exists only because shared providers require one.
    "local27": {
        "name": "local27",
        "api_base_url": "http://127.0.0.1:8081/v1",
        "api_key": "${CCR_LOCAL27_API_KEY}",
        "protocol": "openai",
        "models": ["qwen3.8-27b-mxfp4"],
        "maxInflight": 4,
        # The server defaults to 512 completion tokens when a request omits
        # max_tokens (Codex does); the model's context is 262144.
        "transformer": {
            "use": [["maxtoken", {"max_tokens": 16384, "only_if_missing": True}]]
        },
    },
    # Resident local MLX server (mlx_lm.server, Qwen4-35B-A3B MXFP4) on this
    # Mac. It replaces the 27B as the free crawl-back tier. The server ignores
    # the request model name and needs no auth; the credential reference exists
    # only because shared providers require one.
    # 2026-10-21 user direction: the resident local Qwen3.8-27B MXFP4 MLX
    # server was the very last crawl-back tier for every consumer (standard,
    # interactive/auth, workers), so a cloud-wide outage or exhausted windows
    # still left a serving model. It costs nothing and cannot 429, but it is
    # the slowest and weakest tier, hence last.
    # 2026-12-04 user direction: the resident Qwen4-35B-A3B MXFP4 MLX server
    # replaces the 27B as the final tier. The 27B provider stays registered
    # below so an explicit pin still resolves.
    # 2026-12-06 user direction: the Qwen4-35B Strata path is a shared
    # fallback ahead of the resident local35 MLX, indexed on the model's
    # native 1,048,576-token context. Its server now advertises that window
    # (measured: a 1,013,393-token prompt retrieved a needle with decode at
    # 98.8 tok/s on one RTX 3090 Ti), so the gate is 1,048,576 - 4,096. It is
    # the long-context tool-orchestration seat, not the knowledge frontier.
    # 2026-12-09: registered-not-routed. The server cannot start while
    # torch-guard raises LocalTorchBlockedError inside
    # importlib.util.find_spec("torch") during the transformers import, so
    # 127.0.0.1:8082 refused every connection for 1,099 consecutive attempts
    # through 2026-12-09 and the crawl-back seat served nothing. The
    # definition stays registered so a dated re-approval restores the tier
    # without rewiring credentials. Restore condition: see
    # MACHINE_REGISTERED_NOT_ROUTED["local35"].
    "local35": {
        "name": "local35",
        "api_base_url": "http://127.0.0.1:8082/v1",
        "api_key": "${CCR_LOCAL27_API_KEY}",
        "protocol": "openai",
        "models": ["/Users/kearm/models/Qwen4-35B-A3B-MLX-GPTQ-MXFP4"],
        "maxInflight": 2,
        "transformer": {
            "use": [["maxtoken", {"max_tokens": 16384, "only_if_missing": True}]]
        },
    },
    # Keyed LAN Strata service on B550. The localhost tunnel is ZeroTier-first
    # with authenticated router/LAN and Strix-jump fallbacks, so it never pins
    # a historical IPv4 address. The service enforces the referenced credential.
    # Forcing reasoning off avoids a client that omits an effort spending its
    # output budget in reasoning_content.
    "strata-b550": {
        "name": "strata-b550",
        "api_base_url": "http://127.0.0.1:18081/v1",
        "api_key": "${CCR_STRATA_B550_API_KEY}",
        "protocol": "openai",
        "models": ["qwen4-35b-a3b-strata"],
        "maxInflight": 1,
        "force_reasoning_effort": "none",
        "transformer": {
            "use": [["maxtoken", {"max_tokens": 4096, "only_if_missing": True}]]
        },
    },
    # Lane B: a second full copy of the same Qwen4-35B model on the other
    # RTX 3090 Ti, so the tier can serve two concurrent 1M-context requests.
    # Measured: both lanes reach READY 1048576 and answer concurrently with
    # one model copy per GPU. Same model id on purpose; the provider name is
    # what distinguishes the lane.
    "strata-b550-b": {
        "name": "strata-b550-b",
        "api_base_url": "http://127.0.0.1:18082/v1",
        "api_key": "${CCR_STRATA_B550_API_KEY}",
        "protocol": "openai",
        "models": ["qwen4-35b-a3b-strata"],
        "maxInflight": 1,
        "force_reasoning_effort": "none",
        "transformer": {
            "use": [["maxtoken", {"max_tokens": 4096, "only_if_missing": True}]]
        },
    },
    # 2026-12-09: the local Holo4 provider at 127.0.0.1:1234 is removed with
    # the deleted model. Nothing serves that port and no route names it.
    # Elliot's Tetra vLLM service, kept registered but unrouted on 2026-11-23
    # until live host authorization, the SSH tunnel, its credential reference,
    # and endpoint health are restored together. 2026-12-11: the user
    # authorized tapping the loopback path and the tunnel was activated, but
    # the provider stays unrouted because Tetra's vLLM now serves
    # Qwen/Qwen4-35B-A3B on loopback :30001, not the DeepSeek model this entry
    # still names. The forward is Tetra :30001 to this machine's :18317.
    # Forcing reasoning off prevents the server's high-effort default from
    # spending a rescue request's output budget.
    "tetra-vllm": {
        "name": "tetra-vllm",
        "api_base_url": "http://127.0.0.1:18317/v1",
        "api_key": "${CCR_TETRA_VLLM_API_KEY}",
        "protocol": "openai",
        "models": ["deepseek-ai/DeepSeek-V4.1-Flash"],
        "maxInflight": 1,
        "force_reasoning_effort": "none",
        "transformer": {
            "use": [["maxtoken", {"max_tokens": 32768, "only_if_missing": True}]]
        },
    },
    "minimax": {
        "name": "minimax",
        "api_base_url": "https://api.minimax.io/anthropic/v1",
        "api_key": "${CCR_MINIMAX_API_KEY}",
        "protocol": "anthropic",
        "auth_header": "authorization",
        # 2026-12-04 user direction: both MiniMax-M4 (direct-only first
        # judgment seat) and MiniMax-M3.1-Flash (task-worker primary and
        # flat-rate fallback tier) are active. Listing MiniMax-M3.1-Flash in
        # models lets the dispatch guard serve M3-family requests as
        # MiniMax-M3.1-Flash while MiniMax-M4 keeps its own ID.
        "models": ["MiniMax-M4", "DeepSeek-Flash", "MiniMax-M3.1-Flash"],
        # Required for MiniMax compatibility: adaptive thinking injection and
        # malformed-output sanitization live in the transformer. Without this
        # the registry builds an empty chain and neither runs.
        "transformer": {"use": ["minimax"]},
        # 2026-10-25 user direction: no static prefill-token budget. The
        # 250K budget added 2026-10-22 assumed deferred large prefills could
        # fall into a healthy chain; while Z.AI's 5-hour window was
        # exhausted, deferral became queueing and 400-560K Codex turns
        # serialized MiniMax. Count AIMD (8 initial, 64 max) now bounds
        # request concurrency; token-volume 429s, if they return, cut that
        # limit reactively instead of queueing work locally.
    },
    "gemini-api": {
        "name": "gemini-api",
        "api_base_url": "https://generativelanguage.googleapis.com/v1beta/openai",
        "api_key": "${GEMINI_API_KEY}",
        "protocol": "openai",
        "models": ["gemini-4-hydrogen"],
    },
}
# os.umask is process-global and not atomic, so a set/restore dance inside each
# write leaves a window where an importing thread creates files mode 0666.
# Reading it once at import confines that window to interpreter startup.
UMASK = os.umask(0)
os.umask(UMASK)

# Whole-body integrity pin for the machine policy JSON. The structural gate
# below checks routes, listener registrations, and provider definitions, but an
# editor could still change an unconstrained field. Any change to the approved
# policy body must update this pin in the same reviewed source change.
MACHINE_POLICY_INTEGRITY_SHA256 = (
    # 2026-12-05: govern Router.quotaSources ("minimax") and Router.tierGates
    # ("minimax,MiniMax-M4" on config.json and config-auth.json only, with a
    # 100K prompt ceiling, 50% 5h / 20% weekly reserve floor, and
    # promoteToFront enabled so friendly-alias main traffic consumes the idle
    # MiniMax bar while reserving headroom for M3.1-Flash workers) in the
    # shared policy while keeping workers.json and reviewers.json
    # ungated.
    # 2026-12-04: register a second named Z.AI key option ("zai-alt",
    # ${CCR_ZAI_ALT_API_KEY}) and route it behind the primary coding-plan
    # key as a lower-priority fallback seat for the same GLM models.
    # 2026-12-09: remove the dead local Holo4 provider (127.0.0.1:1234) and
    # its three consumer direct routes along with the deleted model.
    # 2026-12-09: remove the two dead seats from the shared chain,
    # `zai-alt,glm-5.4` and
    # `local35,/Users/kearm/models/Qwen4-35B-A3B-MLX-GPTQ-MXFP4`. Both
    # providers stay registered and unrouted, so the policy body changes only
    # in its routes list: version, providers, quota_sources, and consumers
    # are byte-identical to the previous body. Recomputed with the same
    # hashing load_policy applies to the machine policy body,
    # sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest().
    # 2026-12-10 (Phase 3.5D + PR #106 Kilo review): deploy priority-stratified
    # MiniMax quota gates, 15:00-01:00 UTC (23:00-09:00 UTC+8 / 07:00-17:00 PST)
    # off-peak windowOverrides with explicit reasoningPolicy thresholds,
    # reset-taper floors, and reasoningPolicy across all four consumers
    # (main/auth M4 + M3.1-Flash, worker M3.1-Flash + direct M4 with
    # bypassOnDirect=False, and OCR M3.1-Flash with bypassOnDirect=False).
    # Recomputed with the same hashing load_policy applies to the machine
    # policy body, sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest().
    # 2026-12-10 (Phase 3.5E): deploy reasoningPolicy-only tier gates for
    # zai,glm-5.4, zai,glm-5.3-flash, and gemini-api,gemini-4-hydrogen across
    # all four consumers while preserving all existing tiers and MiniMax/Strata
    # gates verbatim.
    # 2026-12-14: add maxPromptTokens 180000 to every MiniMax-M3.1-Flash
    # gate, remove the dead strata-b550* tierGates and the
    # gemini-api,gemini-4-hydrogen gate from all four consumers, remove
    # gemini-api,gemini-4-hydrogen from the shared chain, and register
    # gemini-api as registered-not-routed. Provider definitions are
    # unchanged. Recomputed with the same hashing load_policy applies,
    # sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest().
    # 2026-12-15: rename consumer keys glm-workers.json -> workers.json and
    # ocr-reviewers.json -> reviewers.json with GLM-first tiers and gates
    # unchanged. Recomputed with sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest().
    # 2026-12-15: set compactionMaxEffort="inherit" on the four Z.AI gates
    # (effort-keyed cache prefix) so compaction no longer clamps to low;
    # MiniMax gates keep the default. Recomputed with
    # sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest().
    # 2026-12-16: operator-directed MiniMax 5h saturation retune. Lower the
    # DeepSeek-Flash gate base floors to 20%/15% interval/weekly and promotion
    # thresholds to 60%/20%, lower both off-peak window overrides to 10%/10%
    # floors with 15%/15% promotion, and lower the background worker
    # M3.1-Flash peak interval floor from 35% to 20%. Recomputed with
    # sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest().
    # 2026-12-16: remove the dead zai-alt provider (backup account had no
    # active coding plan and answered HTTP 429 insufficient_quota) from the
    # provider list and the registered-not-routed map. Routes, consumers,
    # other providers, and tier gates are unchanged. Recomputed with
    # sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest().
    # 2026-12-17: publish the zai cacheReadDiscount 0.2391 derived from the
    # GLM-5.4 Coding Plan credit multipliers (cached 1.1 / input 4.6) so the
    # Codex local-epoch compaction gate prices cached input correctly.
    # Routes, consumers, quota sources, and other providers are unchanged.
    # Recomputed with sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest().
    # 2026-12-17 (follow-up): operator direction to let requests through once
    # the quota floors pass instead of shrinking prompt eligibility with
    # remaining quota. Every MiniMax tier gate now carries maxPromptTokens
    # 1,000,000 (the published 1M-token model context window) and no
    # maxPromptTokensAtFullQuota, across base gates and window overrides.
    # Recomputed with sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest().
    # 2026-12-22 Pass 2: workers.json now has primary zai,glm-5.3-flash,
    # explicit tier order [zai,glm-5.3-flash, minimax,DeepSeek-Flash,
    # zai,glm-5.4, minimax,MiniMax-M3.1-Flash], stickySessions enabled with a
    # 1h TTL, and Router.dynamicOrder enabled over all four worker tiers
    # (including non-overlapping UTC cost windows, Z.AI 0.7609 measured cache
    # savings, and the 2026-12-24 GLM-5.3-Flash base-cost override). Both the
    # worker DeepSeek-Flash and worker GLM-5.4 gates drop static promoteToFront
    # so dynamicOrder owns promotion cleanly across all worker tiers; reviewers
    # and main/auth keep their static promotion gates. Recomputed with
    # sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest().
    # 2026-12-24 operator direction: workers.json promotes zai,glm-5.4 to
    # primary and explicit-tier leader, and the dynamic tier scorer moves it
    # ahead of post-cutover GLM-5.3-Flash with baseWeight 2.5 / baseCost 1.0.
    # The existing cost windows, gates, sticky sessions, quota sources, and
    # every other consumer are unchanged. Recomputed with
    # sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest().
    # 2026-12-24 (worker retune): drop the unmeasured Z.AI maxInflight 4 cap
    # so concurrency follows real upstream 429 feedback and dynamicOrder like
    # minimax, and move workers.json to a GLM-5.3-Flash-first order
    # (zai,glm-5.3-flash -> minimax,DeepSeek-Flash -> zai,glm-5.4 ->
    # minimax,MiniMax-M3.1-Flash) with scorer weights 1.4/1.2/1.0/0.6.
    # Existing cost windows, gates, sticky sessions, quota sources, and
    # every other consumer are unchanged. Recomputed with
    # sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest().
    # 2026-12-24 (dynamic-flag completion): explicitly declare Router.hedging
    # (disabled, 10s TTFT threshold), stickySessions, and dynamicOrder for all
    # four consumers so none silently inherits omitted settings. Recomputed
    # with sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest().
    # 2026-12-26: restore strata-b550,qwen4-35b-a3b-strata as the shared
    # lowest-priority tail. Add its no-quota 1,044,480-token context gate to
    # every consumer and its 0.15-baseWeight dynamic tier to workers.json.
    # Recomputed with sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest().
    "7ece85f3c525945aab5ad65bec0d0ca90d5bd668a293628c924a087ceff4f0c9"
)


def recovery_pre_snapshot(label: str) -> dict[str, Any]:
    """Take a best-effort recovery snapshot without blocking a config write."""
    try:
        script_root = Path(__file__).resolve().parent
        if str(script_root) not in sys.path:
            sys.path.insert(0, str(script_root))
        from ccr_recovery import pre_snapshot

        return pre_snapshot(label=label)
    except (ImportError, OSError) as error:
        message = {
            "ok": False,
            "label": label,
            "error": f"{type(error).__name__}: {error}",
        }
        print(
            f"ccr-recovery: pre-write snapshot failed to launch: {message['error']}",
            file=sys.stderr,
        )
        return message


def should_recovery_snapshot(root: Path) -> bool:
    """Only the governed machine root receives machine-surface snapshots."""
    return root.resolve() == MACHINE_ROOT.resolve()


def read_json(path: Path) -> dict[str, Any]:
    value = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(value, dict):
        raise TypeError(f"Expected an object: {path.name}")
    return value


def policy_digest(policy: dict[str, Any]) -> str:
    """Hash the policy body used by both the integrity pin and Router.policySha256."""
    return hashlib.sha256(json.dumps(policy, sort_keys=True).encode()).hexdigest()


def default_policy() -> dict[str, Any]:
    """Return the canonical machine fallback policy."""
    consumers: dict[str, dict[str, Any]] = {}
    for name, primary in MACHINE_CONSUMERS.items():
        settings: dict[str, Any] = {
            "primary": primary,
            "additional_routes": list(MACHINE_CONSUMER_ADDITIONAL_ROUTES.get(name, ())),
            "direct_routes": list(MACHINE_CONSUMER_DIRECT_ROUTES.get(name, ())),
        }
        tier_gates = MACHINE_CONSUMER_TIER_GATES.get(name)
        if tier_gates:
            settings["tier_gates"] = copy.deepcopy(tier_gates)
        if name in MACHINE_CONSUMER_TIERS:
            settings["tiers"] = list(MACHINE_CONSUMER_TIERS[name])
        settings["hedging"] = copy.deepcopy(MACHINE_CONSUMER_HEDGING[name])
        if name in MACHINE_CONSUMER_STICKY_SESSIONS:
            settings["sticky_sessions"] = copy.deepcopy(
                MACHINE_CONSUMER_STICKY_SESSIONS[name]
            )
        if name in MACHINE_CONSUMER_DYNAMIC_ORDER:
            settings["dynamic_order"] = copy.deepcopy(
                MACHINE_CONSUMER_DYNAMIC_ORDER[name]
            )
        consumers[name] = settings
    return {
        "version": 1,
        "routes": list(MACHINE_ROUTE_CHAIN),
        "providers": copy.deepcopy(list(MACHINE_SHARED_PROVIDERS.values())),
        "quota_sources": copy.deepcopy(MACHINE_QUOTA_SOURCES),
        "consumers": consumers,
    }


def load_policy(root: Path = ROOT) -> dict[str, Any]:
    policy = read_json(root / "fallback-policy.json")
    if policy.get("version") != 1:
        raise ValueError("Unsupported fallback policy version")
    routes = policy.get("routes")
    if (
        not isinstance(routes, list)
        or not routes
        or any(not isinstance(r, str) or r.count(",") != 1 for r in routes)
        or len(set(routes)) != len(routes)
    ):
        raise ValueError("Policy routes must be a nonempty unique provider,model list")
    quota_sources = policy.get("quota_sources", {})
    if not isinstance(quota_sources, dict) or any(
        not isinstance(source_name, str)
        or not source_name
        or not isinstance(source_spec, dict)
        for source_name, source_spec in quota_sources.items()
    ):
        raise ValueError("Policy quota_sources must map source names to objects")
    consumers = policy.get("consumers")
    if not isinstance(consumers, dict) or not consumers:
        raise ValueError("Policy requires registered consumers")
    reserved = {"fallback-policy.json", "runtime-credentials.json"}
    for name, settings in consumers.items():
        # Metacharacters are rejected because consumer names are interpolated
        # into literal staging-file scans; a pattern like "wor[k].json" would
        # match unrelated dot-files instead of that consumer's staging files.
        if (
            Path(name).name != name
            or not name.endswith(".json")
            or name in reserved
            or set(name) & set("*?[]")
        ):
            raise ValueError(
                "Consumer names must be plain JSON basenames without glob"
                " metacharacters or policy-file collisions"
            )
        if not isinstance(settings, dict) or not isinstance(
            settings.get("primary"), str
        ):
            raise TypeError(f"Missing primary route for {name}")
        extras = settings.get("additional_routes", [])
        if not isinstance(extras, list) or any(not isinstance(r, str) for r in extras):
            raise ValueError(f"Invalid additional routes for {name}")
        direct = settings.get("direct_routes", [])
        if not isinstance(direct, list) or any(
            not isinstance(r, str) or r.count(",") != 1 for r in direct
        ):
            raise ValueError(f"Invalid direct routes for {name}")
        tier_gates = settings.get("tier_gates", {})
        if not isinstance(tier_gates, dict) or any(
            not isinstance(route, str)
            or route.count(",") != 1
            or not isinstance(gate, dict)
            for route, gate in tier_gates.items()
        ):
            raise ValueError(f"Invalid tier gates for {name}")
        explicit_tiers = settings.get("tiers")
        if explicit_tiers is not None and (
            not isinstance(explicit_tiers, list)
            or any(
                not isinstance(route, str) or route.count(",") != 1
                for route in explicit_tiers
            )
            or len(set(explicit_tiers)) != len(explicit_tiers)
        ):
            raise ValueError(f"Invalid explicit tiers for {name}")
        hedging = settings.get("hedging")
        if hedging is not None:
            hedging_threshold = (
                hedging.get("ttftThresholdMs") if isinstance(hedging, dict) else None
            )
            if (
                not isinstance(hedging, dict)
                or set(hedging) - {"enabled", "ttftThresholdMs"}
                or type(hedging.get("enabled")) is not bool
                or (
                    "ttftThresholdMs" in hedging
                    and (type(hedging_threshold) is not int or hedging_threshold <= 0)
                )
            ):
                raise ValueError(f"Invalid hedging for {name}")
        sticky_sessions = settings.get("sticky_sessions")
        if sticky_sessions is not None:
            sticky_ttl = (
                sticky_sessions.get("ttlMs") if isinstance(sticky_sessions, dict) else None
            )
            if (
                not isinstance(sticky_sessions, dict)
                or set(sticky_sessions) - {"enabled", "ttlMs"}
                or type(sticky_sessions.get("enabled")) is not bool
                or (
                    "ttlMs" in sticky_sessions
                    and (type(sticky_ttl) is not int or sticky_ttl <= 0)
                )
            ):
                raise ValueError(f"Invalid sticky sessions for {name}")
        dynamic_order = settings.get("dynamic_order")
        if dynamic_order is not None:
            order_enabled = (
                dynamic_order.get("enabled")
                if isinstance(dynamic_order, dict)
                else None
            )
            if (
                not isinstance(dynamic_order, dict)
                or type(order_enabled) is not bool
                or (order_enabled is False and set(dynamic_order) != {"enabled"})
                or (
                    order_enabled is True
                    and set(dynamic_order) - {"enabled", "tiers", "weights"}
                )
            ):
                raise ValueError(f"Consumer {name} dynamic_order must be enabled")
            elif dynamic_order.get("enabled") is True:
                order_tiers = dynamic_order.get("tiers")
                if not isinstance(order_tiers, list) or not order_tiers:
                    raise ValueError(f"Consumer {name} dynamic_order requires tiers")
                order_routes: list[str] = []
                for entry in order_tiers:
                    if not isinstance(entry, dict):
                        raise TypeError(
                            f"Consumer {name} has invalid dynamic_order tier"
                        )
                    route = entry.get("route")
                    if not isinstance(route, str) or route.count(",") != 1:
                        raise ValueError(
                            f"Consumer {name} has invalid dynamic_order route:"
                            f" {route!r}"
                        )
                    order_routes.append(route)
                    source_name = entry.get("quotaSource")
                    if source_name is not None and (
                        not isinstance(source_name, str)
                        or source_name not in quota_sources
                    ):
                        raise ValueError(
                            f"Consumer {name} dynamic_order tier {route} references"
                            f" unknown quota source: {source_name}"
                        )
                if len(set(order_routes)) != len(order_routes):
                    raise ValueError(
                        f"Consumer {name} has duplicate dynamic_order tiers"
                    )
    if root.resolve() == MACHINE_ROOT.resolve():
        if tuple(routes) != MACHINE_ROUTE_CHAIN:
            raise ValueError(
                "Machine fallback routes do not match the approved source policy:"
                f" expected {list(MACHINE_ROUTE_CHAIN)}"
            )
        # A provider listed as registered-not-routed must stay out of the
        # chain: routing it again without a dated re-approval would put the
        # dead seat back into the automatic cascade and reproduce the capacity
        # noise this map exists to keep out.
        routed_providers = {route.split(",", 1)[0] for route in MACHINE_ROUTE_CHAIN}
        conflict = sorted(routed_providers & set(MACHINE_REGISTERED_NOT_ROUTED))
        if conflict:
            raise ValueError(
                "Registered-not-routed providers must not be routed:"
                f" {conflict}. Restore condition: "
                f" { {name: MACHINE_REGISTERED_NOT_ROUTED[name] for name in conflict} }"
            )
        if set(consumers) != set(MACHINE_CONSUMERS):
            missing = sorted(set(MACHINE_CONSUMERS) - set(consumers))
            extra = sorted(set(consumers) - set(MACHINE_CONSUMERS))
            raise ValueError(
                "Machine listener registrations do not match the approved source"
                f" policy: missing={missing}, extra={extra}"
            )
        for name, expected_primary in MACHINE_CONSUMERS.items():
            if consumers[name]["primary"] != expected_primary:
                raise ValueError(
                    f"Consumer {name} primary must remain {expected_primary}"
                )
            expected_extras = list(MACHINE_CONSUMER_ADDITIONAL_ROUTES.get(name, ()))
            if consumers[name].get("additional_routes", []) != expected_extras:
                raise ValueError(
                    f"Consumer {name} additional routes must remain {expected_extras}"
                )
            expected_direct = list(MACHINE_CONSUMER_DIRECT_ROUTES.get(name, ()))
            if consumers[name].get("direct_routes", []) != expected_direct:
                raise ValueError(
                    f"Consumer {name} direct routes must remain {expected_direct}"
                )
            expected_tier_gates = MACHINE_CONSUMER_TIER_GATES.get(name)
            if expected_tier_gates is None:
                if "tier_gates" in consumers[name]:
                    raise ValueError(f"Consumer {name} must not configure tier gates")
            elif consumers[name].get("tier_gates") != expected_tier_gates:
                raise ValueError(
                    f"Consumer {name} tier gates must remain {expected_tier_gates}"
                )
            expected_tiers = MACHINE_CONSUMER_TIERS.get(name)
            if expected_tiers is None:
                if "tiers" in consumers[name]:
                    raise ValueError(
                        f"Consumer {name} must not configure explicit tiers"
                    )
            elif consumers[name].get("tiers") != list(expected_tiers):
                raise ValueError(
                    f"Consumer {name} tiers must remain {list(expected_tiers)}"
                )
            expected_hedging = MACHINE_CONSUMER_HEDGING.get(name)
            if expected_hedging is None:
                if "hedging" in consumers[name]:
                    raise ValueError(f"Consumer {name} must not configure hedging")
            elif consumers[name].get("hedging") != expected_hedging:
                raise ValueError(
                    f"Consumer {name} hedging must remain {expected_hedging}"
                )
            expected_sticky = MACHINE_CONSUMER_STICKY_SESSIONS.get(name)
            if expected_sticky is None:
                if "sticky_sessions" in consumers[name]:
                    raise ValueError(
                        f"Consumer {name} must not configure sticky sessions"
                    )
            elif consumers[name].get("sticky_sessions") != expected_sticky:
                raise ValueError(
                    f"Consumer {name} sticky sessions must remain {expected_sticky}"
                )
            expected_order = MACHINE_CONSUMER_DYNAMIC_ORDER.get(name)
            if expected_order is None:
                if "dynamic_order" in consumers[name]:
                    raise ValueError(
                        f"Consumer {name} must not configure dynamic order"
                    )
            elif consumers[name].get("dynamic_order") != expected_order:
                raise ValueError(
                    f"Consumer {name} dynamic order must remain {expected_order}"
                )
        shared = {
            provider["name"]: provider
            for provider in policy.get("providers", [])
            if isinstance(provider, dict) and isinstance(provider.get("name"), str)
        }
        if shared != MACHINE_SHARED_PROVIDERS:
            raise ValueError(
                "Machine shared provider definitions do not match the approved"
                f" source policy: expected {sorted(MACHINE_SHARED_PROVIDERS)}"
            )
        if quota_sources != MACHINE_QUOTA_SOURCES:
            raise ValueError(
                "Machine quota sources do not match the approved source policy:"
                f" expected {sorted(MACHINE_QUOTA_SOURCES)}"
            )
        observed = policy_digest(policy)
        if observed != MACHINE_POLICY_INTEGRITY_SHA256:
            raise ValueError(
                "Machine policy body does not match the approved integrity pin:"
                f" expected {MACHINE_POLICY_INTEGRITY_SHA256}, got {observed}."
                " Update the reviewed source pin, not the JSON."
            )
    return policy


def derive(
    config: dict[str, Any], policy: dict[str, Any], consumer: str
) -> dict[str, Any]:
    """Keep the primary first, shared final fallback last, and existing client settings."""
    settings = policy["consumers"][consumer]
    chain = policy["routes"]
    primary = settings["primary"]
    direct_routes = settings.get("direct_routes", [])
    # B550 Strata is the shared final fallback. Main, auth, and OCR use
    # zai,glm-5.4 as their primary. A consumer whose primary is the final
    # fallback is allowed: deduplication keeps that tier first and the
    # remaining chain follows it. What stays forbidden is an additional route
    # pushing a different tier behind the final fallback.
    candidates = [
        primary,
        *settings.get("additional_routes", []),
        *chain[:-1],
        chain[-1],
    ]
    default_tiers = list(dict.fromkeys(candidates))
    explicit_tiers = settings.get("tiers")
    if explicit_tiers is None:
        tiers = default_tiers
        if chain[-1] not in tiers or (tiers[-1] != chain[-1] and primary != chain[-1]):
            raise ValueError("Additional routes cannot move the final fallback")
    else:
        # An explicit order may reorder the configured route set (workers.json
        # puts the M3.1-Flash reserve fallback last), but it may not add or
        # drop a route: that would silently widen or narrow the consumer's
        # approved chain.
        tiers = list(dict.fromkeys(explicit_tiers))
        if len(tiers) != len(explicit_tiers):
            raise ValueError(f"Consumer {consumer} has duplicate explicit tiers")
        if set(tiers) != set(default_tiers):
            raise ValueError(
                f"Consumer {consumer} explicit tiers must reorder the configured"
                " route set"
            )
    result = copy.deepcopy(config)
    # A silent last-wins overwrite would hide a misconfigured duplicate entry,
    # so collisions in either list are rejected like duplicate routes are.
    providers: dict[str, dict[str, Any]] = {}
    for provider in result["Providers"]:
        if provider["name"] in providers:
            raise ValueError(
                f"Consumer {consumer} defines provider {provider['name']} more than once"
            )
        providers[provider["name"]] = provider
    shared: set[str] = set()
    for provider in policy.get("providers", []):
        if not isinstance(provider, dict) or not isinstance(provider.get("name"), str):
            raise TypeError("Invalid shared provider definition")
        key = provider.get("api_key", "")
        if not isinstance(key, str) or ENV_REF.fullmatch(key) is None:
            raise ValueError(
                "Shared providers require environment credential references"
            )
        if provider["name"] in shared:
            raise ValueError(
                f"Policy defines shared provider {provider['name']} more than once"
            )
        shared.add(provider["name"])
        providers[provider["name"]] = copy.deepcopy(provider)
    for route in tiers:
        parts = route.split(",", 1)
        models = providers.get(parts[0], {}).get("models") if len(parts) == 2 else None
        if len(parts) != 2 or not isinstance(models, list) or parts[1] not in models:
            raise ValueError(f"Consumer {consumer} has an unavailable route: {route}")
    for route in direct_routes:
        if route in tiers:
            raise ValueError(
                f"Consumer {consumer} direct route must not be a fallback tier: {route}"
            )
        parts = route.split(",", 1)
        models = providers.get(parts[0], {}).get("models") if len(parts) == 2 else None
        if len(parts) != 2 or not isinstance(models, list) or parts[1] not in models:
            raise ValueError(f"Consumer {consumer} has an unavailable route: {route}")
    required_providers = {route.split(",", 1)[0] for route in (*tiers, *direct_routes)}
    active_routes = {*tiers, *direct_routes}
    result["Providers"] = [
        provider
        for provider in providers.values()
        if provider["name"] in required_providers
    ]
    for provider in result["Providers"]:
        provider["models"] = [
            model
            for model in provider.get("models", [])
            if f"{provider['name']},{model}" in active_routes
        ]
    router = result["Router"]
    aliases = router.get("modelAliases")
    if isinstance(aliases, dict):

        def alias_route(value: Any) -> str | None:
            if isinstance(value, str):
                return value
            if isinstance(value, dict) and isinstance(value.get("route"), str):
                return value["route"]
            return None

        result["Router"]["modelAliases"] = {
            name: value
            for name, value in aliases.items()
            if (route := alias_route(value)) is None or route in set(tiers)
        }
    # The /v1/models listing advertises every tier's bare model id, but the
    # router only dispatches qualified provider,model routes and explicit
    # aliases: a bare id with no alias entry silently falls through to
    # Router.default (observed serving zai,glm-5.3 for a requested bare model
    # id). Derive one alias per unambiguous tier model so advertised ids stay
    # routable without hand-editing every consumer; an operator entry is never
    # overridden, and a name two providers share stays unaliased rather than
    # silently choosing a winner, unless both providers are the same upstream
    # service under different credentials, in which case the earlier tier
    # keeps the bare id.
    derived_aliases = result["Router"].get("modelAliases")
    if not isinstance(derived_aliases, dict):
        derived_aliases = {}
        result["Router"]["modelAliases"] = derived_aliases
    claims: dict[str, list[str]] = {}
    for route in tiers:
        model = route.partition(",")[2]
        if model:
            claims.setdefault(model, []).append(route)
    for model, claimants in claims.items():
        # One model id can be claimed by two tiers when the same upstream is
        # registered twice under different credentials: zai and zai-alt are
        # one upstream service under two credentials. Those name one product,
        # so the bare id keeps the earlier tier and the primary account keeps
        # the canonical identity; the lower-priority duplicate-key option never
        # takes the bare id over. Two different providers stay ambiguous.
        if model in derived_aliases:
            continue
        if len(claimants) == 1:
            derived_aliases[model] = claimants[0]
            continue
        bases = {
            providers.get(route.partition(",")[0], {}).get("api_base_url")
            for route in claimants
        }
        if len(bases) == 1 and None not in bases:
            derived_aliases[model] = claimants[0]
    # Stable client handle: a pin like Codex's `ccr-primary` follows the
    # consumer's primary tier across cordons and restores without restarting
    # long-lived clients, which read their model pin only at process start.
    derived_aliases["ccr-primary"] = primary
    if router.get("topK") is not None:
        raise ValueError(
            f"Consumer {consumer} must remove topK before using strict fallback"
        )
    router.update(
        default=primary, tiers=tiers, strictTierOrder=True, ignoreDirect=False
    )
    # The Strata route serves the model's native 1,048,576-token context, and a
    # cold full-window prefill measured 343.7 s at 1,013,393 prompt tokens.
    # The first-event timeout must clear that, or a legitimate long-context
    # request fails over before the first token ever arrives.
    #
    # The router reads the first-event timeout from the per-tier retry map.
    # RouterConfig has no streamFirstEventTimeoutMs field, so a router-level
    # value is dropped by serde and the per-tier default of 120000 ms applies
    # instead, which is below the measured 343.7 s prefill. Write it where the
    # router reads it, and drop the key that was silently ignored.
    #
    # One attempt per tier keeps each tier's own budget honest: the Strata
    # tiers get 600 s for that prefill and each fallback tier gets 120 s.
    # Retrying a tier that has already missed its first event buys nothing and
    # starves the healthy tier behind it. The per-tier budgets alone sum past
    # the review profile (600 + 600 + 5 * 120 = 1800 s, and two hung Strata
    # tiers plus fallbacks exceed it), so the cascade also carries a true
    # per-request deadline that clamps every attempt and stops the cascade.
    router.pop("streamFirstEventTimeoutMs", None)
    tier_retries: dict[str, Any] = {}
    for route in tiers:
        provider_name = route.partition(",")[0]
        provider = providers.get(provider_name, {})
        tier_name = provider.get("tier_name") or provider_name
        tier_retries[tier_name] = {
            "max_retries": 0,
            "streamFirstEventTimeoutMs": MACHINE_TIER_FIRST_EVENT_TIMEOUT_MS.get(
                route, MACHINE_DEFAULT_FIRST_EVENT_TIMEOUT_MS
            ),
        }
    router["tierRetries"] = tier_retries
    # A true per-request cascade deadline, independent of retrySweeps, which
    # clamps each attempt's budget to the remaining time and stops the
    # cascade once it passes. It must clear the largest per-tier first-event
    # budget (the 600 s Strata prefill) so that prefill stays expressible.
    router["requestDeadlineMs"] = MACHINE_REQUEST_DEADLINE_MS
    result["API_TIMEOUT_MS"] = max(int(result.get("API_TIMEOUT_MS", 0)), 1_800_000)
    tier_gates = settings.get("tier_gates")
    policy_quota_sources = policy.get("quota_sources", {})
    referenced_sources: dict[str, Any] = {}
    if tier_gates:
        router["tierGates"] = copy.deepcopy(tier_gates)
        for route, gate in tier_gates.items():
            if not isinstance(gate, dict):
                raise TypeError(
                    f"Consumer {consumer} has invalid tier gate for {route}"
                )
            source_name = gate.get("quotaSource")
            if source_name is None:
                continue
            if not isinstance(source_name, str) or not source_name:
                raise ValueError(
                    f"Consumer {consumer} tier gate {route} has invalid quotaSource"
                )
            if source_name not in policy_quota_sources:
                raise ValueError(
                    f"Consumer {consumer} tier gate {route} references unknown quota"
                    f" source: {source_name}"
                )
            referenced_sources[source_name] = copy.deepcopy(
                policy_quota_sources[source_name]
            )
    else:
        router.pop("tierGates", None)
    sticky_sessions = settings.get("sticky_sessions")
    if sticky_sessions is not None:
        router["stickySessions"] = copy.deepcopy(sticky_sessions)
    hedging = settings.get("hedging")
    if hedging is not None:
        router["hedging"] = copy.deepcopy(hedging)
    dynamic_order = settings.get("dynamic_order")
    if dynamic_order is not None:
        order = copy.deepcopy(dynamic_order)
        for entry in order.get("tiers", []):
            if not isinstance(entry, dict):
                raise TypeError(f"Consumer {consumer} has invalid dynamic_order tier")
            route = entry.get("route")
            if route not in active_routes:
                raise ValueError(
                    f"Consumer {consumer} dynamic_order route is unavailable: {route}"
                )
            source_name = entry.get("quotaSource")
            if source_name is not None:
                if (
                    not isinstance(source_name, str)
                    or source_name not in policy_quota_sources
                ):
                    raise ValueError(
                        f"Consumer {consumer} dynamic_order tier {route} references"
                        f" unknown quota source: {source_name}"
                    )
                referenced_sources[source_name] = copy.deepcopy(
                    policy_quota_sources[source_name]
                )
        router["dynamicOrder"] = order
    if referenced_sources:
        router["quotaSources"] = referenced_sources
    else:
        router.pop("quotaSources", None)
    # The digest identifies the policy body that produced this consumer. It is
    # emitted for every consumer so /health?details=1 and /v1/routing/state can
    # attest which policy a listener actually loaded.
    router["policySha256"] = policy_digest(policy)
    sweeps = router.get("retrySweeps")
    if not isinstance(sweeps, dict) or sweeps.get("enabled") is not True:
        raise ValueError(f"Consumer {consumer} must enable native retry sweeps")
    for name in ("sweepCooldownMs", "maxSweeps", "maxHoldMs"):
        if name in sweeps:
            value = sweeps[name]
            minimum = 1 if name == "sweepCooldownMs" else 0
            if type(value) is not int or value < minimum:
                raise ValueError(f"Consumer {consumer} has invalid retrySweeps.{name}")
    if sweeps.get("enabled") is True and sweeps.get("maxHoldMs") == 0:
        # Goverened listeners must not preserve a legacy infinite hold. The
        # source policy can be changed only deliberately, with tests and review.
        sweeps["maxHoldMs"] = 60_000
    return result


def atomic_json(path: Path, value: dict[str, Any]) -> None:
    """Replace one complete configuration; never leave a partially written file."""
    # realpath keeps a dotfile-managed symlink a symlink: replacing the link
    # itself would silently detach the operator's source of truth.
    path = Path(os.path.realpath(path))
    # mkstemp stages at mode 0600 and os.replace keeps the staging mode, so
    # restore the destination's own mode; a first write uses the umask default
    # a plain file creation would get, because a fixed 0600 config is unreadable
    # for the service user in deploy/ccr-rust.service.
    mode = path.stat().st_mode & 0o777 if path.exists() else 0o666 & ~UMASK
    fd, temporary = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as output:
            # fchmod through the wrapper: if it raises, the context manager
            # closes the descriptor instead of leaking the raw fd.
            os.fchmod(output.fileno(), mode)
            json.dump(value, output, indent=2)
            output.write("\n")
            output.flush()
            os.fsync(output.fileno())
        os.replace(temporary, path)
        # The rename itself is not durable until the directory entry is synced,
        # but some filesystems reject directory fsync outright; the write has
        # already committed, so that failure must not abort remaining consumers.
        try:
            directory = os.open(path.parent, os.O_RDONLY)
            try:
                os.fsync(directory)
            finally:
                os.close(directory)
        except OSError:
            pass
    finally:
        Path(temporary).unlink(missing_ok=True)


def staging_files(consumer: Path) -> list[Path]:
    """Staging files for one consumer, beside its symlink-resolved target."""
    # atomic_json stages beside the realpath target, so a symlinked consumer's
    # stranded files live in the target's directory, never in the policy root.
    resolved = Path(os.path.realpath(consumer))
    return [c for c in resolved.parent.glob(f".{resolved.name}.*") if c.is_file()]


def prepare(
    root: Path = ROOT,
) -> tuple[
    dict[str, Any],
    dict[str, tuple[dict[str, Any], dict[str, Any]]],
    list[str],
]:
    policy = load_policy(root)
    # A crash between fsync and replace strands a dot-prefixed staging file.
    # A matching name proves nothing about ownership: an operator backup or a
    # concurrent writer's in-flight staging file can match the same pattern, and
    # check is documented read-only. So stale files are reported, never deleted.
    stale = sorted(
        {
            str(candidate)
            for name in policy["consumers"]
            for candidate in staging_files(root / name)
        }
    )
    snapshots: dict[str, tuple[dict[str, Any], dict[str, Any]]] = {}
    for name in policy["consumers"]:
        on_disk = read_json(root / name)
        snapshots[name] = (on_disk, derive(on_disk, policy, name))
    return policy, snapshots, stale


def validator_binary() -> str | None:
    """Resolve the ccr-rust binary used to validate generated configs.

    ``CCR_RUST_BIN`` is authoritative when set: a stale or missing override
    must surface as ``validator_unavailable`` instead of silently validating
    with a different binary. Otherwise resolve ``ccr-rust`` from ``PATH``.
    """
    override = os.environ.get("CCR_RUST_BIN")
    if override:
        candidate = Path(override)
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
        return shutil.which(override)
    return shutil.which("ccr-rust")


def _validate_generated_config(
    binary: str, consumer: str, config: dict[str, Any]
) -> dict[str, Any]:
    """Run ``ccr-rust validate`` on one generated consumer config."""
    with tempfile.TemporaryDirectory(prefix="ccr-fallback-validate-") as directory:
        path = Path(directory) / consumer
        path.write_text(json.dumps(config, indent=2) + "\n", encoding="utf-8")
        env = os.environ.copy()
        # Generated configs deliberately keep ${VAR} credential references.
        # Validation is about the serde schema and route wiring, not credential
        # presence, so allow those references to stay raw.
        env["CCR_ALLOW_UNEXPANDED_CREDENTIALS"] = "true"
        try:
            completed = subprocess.run(
                [binary, "--config", str(path), "validate"],
                capture_output=True,
                text=True,
                timeout=VALIDATOR_TIMEOUT_SECONDS,
                env=env,
                check=False,
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            raise ValueError(
                f"ccr-rust validate could not run for {consumer}: {error}"
            ) from error
    if completed.returncode != 0:
        detail = (completed.stderr or completed.stdout or "").strip()
        raise ValueError(
            f"ccr-rust validate rejected {consumer} "
            f"(exit {completed.returncode}): {detail}"
        )
    return {"status": "valid", "returncode": 0}


def validate_generated_configs(
    binary: str | None,
    snapshots: dict[str, tuple[dict[str, Any], dict[str, Any]]],
) -> tuple[dict[str, str], dict[str, dict[str, Any]]]:
    """Validate every generated consumer config, failing closed on rejection."""
    statuses: dict[str, str] = {}
    details: dict[str, dict[str, Any]] = {}
    for name, (_, derived) in snapshots.items():
        if binary is None:
            statuses[name] = "validator_unavailable"
            details[name] = {
                "returncode": None,
                "detail": "ccr-rust not found on PATH or CCR_RUST_BIN",
            }
            continue
        detail = _validate_generated_config(binary, name, derived)
        statuses[name] = detail["status"]
        details[name] = detail
    return statuses, details


def _listener_health(port: int) -> dict[str, Any]:
    """Fetch one listener's /health?details=1 payload with a short timeout."""
    url = f"http://127.0.0.1:{port}/health?details=1"
    try:
        with urllib.request.urlopen(url, timeout=HEALTH_TIMEOUT_SECONDS) as response:
            payload = response.read()
        document = json.loads(payload.decode())
    except (
        OSError,
        urllib.error.URLError,
        http.client.HTTPException,
        json.JSONDecodeError,
        UnicodeDecodeError,
    ) as error:
        return {
            "status": "unreachable",
            "port": port,
            "policy_sha256": None,
            "detail": f"{type(error).__name__}: {error}",
        }
    if not isinstance(document, dict):
        return {
            "status": "mismatch",
            "port": port,
            "policy_sha256": None,
            "detail": "health payload is not a JSON object",
        }
    observed = document.get("policy_sha256")
    if not isinstance(observed, str):
        return {
            "status": "mismatch",
            "port": port,
            "policy_sha256": None,
            "detail": "health payload has no policy_sha256",
        }
    return {
        "status": "reachable",
        "port": port,
        "policy_sha256": observed,
        "detail": None,
    }


def live_health(
    consumers: list[str], policy_sha256: str
) -> tuple[dict[str, str], dict[str, dict[str, Any]]]:
    """Attest each registered listener's live policy digest."""
    statuses: dict[str, str] = {}
    details: dict[str, dict[str, Any]] = {}
    for name in consumers:
        port = MACHINE_CONSUMER_PORTS.get(name)
        if port is None:
            statuses[name] = "not_checked"
            details[name] = {
                "port": None,
                "policy_sha256": None,
                "detail": "listener port is not registered",
            }
            continue
        detail = _listener_health(port)
        if detail["status"] == "unreachable":
            statuses[name] = "unreachable"
        elif detail["policy_sha256"] == policy_sha256:
            statuses[name] = "match"
        else:
            statuses[name] = "mismatch"
        details[name] = detail
    return statuses, details


def sync(root: Path = ROOT, check: bool = False) -> dict[str, Any]:
    policy, snapshots, stale = prepare(root)
    digest = policy_digest(policy)
    changed = [
        name for name, (on_disk, derived) in snapshots.items() if on_disk != derived
    ]
    validation, validation_detail = validate_generated_configs(
        validator_binary(), snapshots
    )
    if not check:
        if changed and should_recovery_snapshot(root):
            recovery_pre_snapshot("pre-sync")
        for name in changed:
            atomic_json(root / name, snapshots[name][1])
    health, health_detail = live_health(list(snapshots), digest)
    return {
        "policy_sha256": digest,
        "changed": changed,
        "consumers": {
            name: derived["Router"]["tiers"] for name, (_, derived) in snapshots.items()
        },
        # Only a run that actually rewrote files requires restarts; under check
        # the drift is reported in changed and nothing was applied.
        "restart_required": [] if check else changed,
        "stale_staging": stale,
        "validation": validation,
        "validation_detail": validation_detail,
        "health": health,
        "health_detail": health_detail,
        "runtime_activation": "not_checked",
    }


def credential_environment(config: dict[str, Any], path: Path | None) -> dict[str, str]:
    env = os.environ.copy()
    values: dict[str, Any] = {}
    if path is not None:
        # Open once and fstat that same handle: a separate stat→read pair lets
        # the mode widen (or the file be swapped) between check and load.
        with open(path, encoding="utf-8") as handle:
            if os.fstat(handle.fileno()).st_mode & 0o077:
                raise ValueError("Runtime credentials must be private (mode 0600)")
            values = json.load(handle)
        if not isinstance(values, dict):
            raise TypeError(f"Expected an object: {path.name}")
    for name in set(ENV_REF.findall(json.dumps(config))):
        value = values.get(name, env.get(name))
        if not isinstance(value, str) or not value:
            raise ValueError(f"Missing runtime credential or variable: {name}")
        env[name] = value
    return env


def _probe_headers(provider: dict[str, Any], secret: str) -> dict[str, str]:
    """Credential headers in the same precedence CCR dispatch uses.

    Responses providers send `Authorization: Bearer`. Anthropic providers send
    the configured `auth_header`, defaulting to `x-api-key`.

    The auth header is returned alone; provider `extra_headers` are merged in
    `_probe_requests` so every attempt carries them alongside the credential,
    the way CCR dispatch does, rather than replacing it.
    """
    protocol = provider.get("protocol", "responses")
    if protocol == "anthropic":
        configured = provider.get("auth_header") or "x-api-key"
        name = str(configured).strip().lower()
        if name in ("authorization", "bearer", "authorization-bearer"):
            return {"Authorization": f"Bearer {secret}"}
        return {name: secret}
    return {"Authorization": f"Bearer {secret}"}


def _probe_requests(
    provider: dict[str, Any], secret: str
) -> list[tuple[str, urllib.request.Request]]:
    """Credential-carrying probes, cheapest first.

    The read-only `/models` listing is preferred. Anthropic-compatible
    upstreams that do not implement it answer 404 or 405, so a single-token
    `/messages` call is the fallback: it is the same request CCR dispatch makes,
    capped at one output token, and only runs after the listing endpoint has
    proved unusable.
    """
    protocol = provider.get("protocol", "responses")
    base = str(provider.get("api_base_url", "")).rstrip("/")
    # Same merge order as CCR dispatch: extra_headers are applied after the
    # auth header, so they override it on a key collision and ride along on
    # every attempt instead of becoming standalone unauthenticated probes.
    headers = {
        **_probe_headers(provider, secret),
        **{
            str(extra_name): extra_value
            for extra_name, extra_value in (provider.get("extra_headers") or {}).items()
            if isinstance(extra_value, str)
        },
    }
    requests: list[tuple[str, urllib.request.Request]] = []
    requests.append(
        (
            "models",
            urllib.request.Request(
                f"{base}/models",
                headers={
                    **headers,
                    "accept": "application/json",
                    "user-agent": "ccr-fallback-policy-preflight/1",
                },
                method="GET",
            ),
        )
    )
    if protocol == "anthropic":
        models = provider.get("models")
        model = models[0] if isinstance(models, list) and models else ""
        body = json.dumps(
            {
                "model": model,
                "max_tokens": 1,
                "messages": [{"role": "user", "content": "ping"}],
            }
        ).encode()
        version = provider.get("anthropic_version") or "2023-06-01"
        requests.append(
            (
                "messages",
                urllib.request.Request(
                    f"{base}/messages",
                    data=body,
                    headers={
                        **headers,
                        "content-type": "application/json",
                        "anthropic-version": version,
                        "user-agent": "ccr-fallback-policy-preflight/1",
                    },
                    method="POST",
                ),
            )
        )
    return requests


def probe_provider(
    provider: dict[str, Any], env: dict[str, str], timeout: float
) -> dict[str, Any]:
    """Authenticate one shared provider against its live endpoint.

    Only the credential path is exercised. No routed listener is touched, and
    neither the credential nor any response body is returned or logged.
    """
    name = provider.get("name")
    base = provider.get("api_base_url")
    if not isinstance(base, str) or not base.startswith(("http://", "https://")):
        return {
            "provider": name,
            "ok": False,
            "status": None,
            "detail": "provider has no usable api_base_url",
        }
    key_ref = provider.get("api_key", "")
    match = ENV_REF.fullmatch(key_ref) if isinstance(key_ref, str) else None
    if match is None:
        return {
            "provider": name,
            "ok": False,
            "status": None,
            "detail": "api_key is not an environment reference",
        }
    secret = env.get(match.group(1))
    if not secret:
        return {
            "provider": name,
            "ok": False,
            "status": None,
            "detail": "credential reference unresolved",
        }
    attempts: list[dict[str, Any]] = []
    for kind, request in _probe_requests(provider, secret):
        header = next(
            iter(
                k
                for k in request.headers
                if k.lower()
                not in ("accept", "content-type", "anthropic-version", "user-agent")
            )
        )
        try:
            with urllib.request.urlopen(
                request, timeout=timeout, context=ssl.create_default_context()
            ) as response:
                status = response.status
                response.read(2048)
            if status < 400:
                return {
                    "provider": name,
                    "ok": True,
                    "status": status,
                    "detail": f"authenticated on {kind} with {header}",
                }
            attempts.append({"probe": kind, "header": header, "status": status})
        except urllib.error.HTTPError as exc:
            attempts.append({"probe": kind, "header": header, "status": exc.code})
            # The body of an auth failure is not needed: the status alone says
            # which credential to rotate, and it may echo secrets.
            exc.close()
        except (urllib.error.URLError, OSError, ValueError) as exc:
            return {
                "provider": name,
                "ok": False,
                "status": None,
                "detail": f"transport failure: {exc}",
            }
    rejected = [a for a in attempts if a["status"] in (401, 403)]
    return {
        "provider": name,
        "ok": False,
        "status": rejected[0]["status"] if rejected else None,
        "detail": "credential rejected" if rejected else "no probe endpoint answered",
        "attempts": attempts,
    }


def preflight(root: Path = ROOT, timeout: float = 15.0) -> dict[str, Any]:
    """Verify every routed shared-provider credential before a route change is trusted.

    A registered provider that no active route references is reported as
    registered_not_routed and never probed: keeping one registered while
    unrouted (an exhausted-balance DeepSeek awaiting top-up, say) must not
    gate route changes on a credential nobody dispatches.
    """
    policy = load_policy(root)
    credentials = root / "runtime-credentials.json"
    if not policy.get("providers"):
        return {"providers": [], "ok": True, "detail": "no shared providers"}
    routed: set[str] = {route.split(",", 1)[0] for route in policy["routes"]}
    for settings in policy["consumers"].values():
        routed.add(settings["primary"].split(",", 1)[0])
        routed |= {
            route.split(",", 1)[0] for route in settings.get("additional_routes", [])
        }
        routed |= {
            route.split(",", 1)[0] for route in settings.get("direct_routes", [])
        }
    shared = [
        provider for provider in policy["providers"] if provider.get("name") in routed
    ]
    env = credential_environment(
        {"probe": json.dumps(shared)}, credentials if credentials.is_file() else None
    )
    results = [probe_provider(p, env, timeout) for p in shared]
    return {
        "providers": results,
        "registered_not_routed": sorted(
            provider.get("name")
            for provider in policy["providers"]
            if provider.get("name") not in routed
        ),
        "ok": all(r["ok"] for r in results),
        "policy_sha256": hashlib.sha256(
            json.dumps(policy, sort_keys=True).encode()
        ).hexdigest(),
    }


def installed_binary() -> Path | None:
    """Resolve the binary from the runtime-test override, cargo, or PATH."""
    candidates = [
        Path(value) for value in (os.environ.get("CCR_TEST_BINARY"),) if value
    ]
    candidates.append(
        Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")
        / "bin"
        / "ccr-rust"
    )
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    found = shutil.which("ccr-rust")
    return Path(found) if found else None


def _probe_binary(binary: Path) -> tuple[bool, bool]:
    """Return (executed_ok, killed_by_sigkill)."""
    try:
        result = subprocess.run(
            [str(binary), "--help"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=30,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return False, False
    return result.returncode == 0, result.returncode in (
        -signal.SIGKILL,
        128 + signal.SIGKILL,
    )


def _binary_executes(binary: Path) -> bool:
    ok, _ = _probe_binary(binary)
    return ok


def _fsync_directory(directory: Path) -> None:
    fd = os.open(directory, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def ensure_binary_executes(binary: Path) -> None:
    """Fail fast, or self-heal, when the kernel refuses to run the binary.

    Incident 2026-12-09: `cp target/release/ccr-rust ~/.cargo/bin/ccr-rust`
    rewrote the live file in place. macOS caches code-signing state per vnode,
    so every exec of that inode was SIGKILLed (OS_REASON_CODESIGNING) while
    `codesign --verify` still passed, and launchd respawned :3456 4,562 times
    over 13 hours without serving. Copying to a sibling path and renaming it
    over the original gives identical bytes a fresh inode, which clears it.
    """
    ok, killed = _probe_binary(binary)
    if ok:
        return
    if not killed:
        raise RuntimeError(
            f"{binary} failed its exec probe without SIGKILL; skipping re-inode"
        )
    target = binary.resolve()
    if not target.is_file():
        raise RuntimeError(f"{binary} resolved to non-file target {target}")
    before = target.stat()
    fd, sibling_name = tempfile.mkstemp(
        prefix=f".{target.name}.reinode.", dir=target.parent
    )
    sibling = Path(sibling_name)
    try:
        with os.fdopen(fd, "wb") as dst, target.open("rb") as src:
            shutil.copyfileobj(src, dst)
            dst.flush()
            os.fsync(dst.fileno())
        os.chmod(sibling, before.st_mode & 0o7777)
        os.utime(sibling, ns=(before.st_atime_ns, before.st_mtime_ns))
        current = target.stat()
        if (current.st_ino, current.st_size, current.st_mtime_ns) != (
            before.st_ino,
            before.st_size,
            before.st_mtime_ns,
        ):
            raise RuntimeError(
                f"{target} changed while re-inoding; refusing to overwrite concurrent install"
            )
        os.replace(sibling, target)
        _fsync_directory(target.parent)
    finally:
        sibling.unlink(missing_ok=True)
    after = target.stat()
    if after.st_ino == before.st_ino:
        raise RuntimeError(f"Re-inoding {target} did not assign a new inode")
    if not _binary_executes(binary):
        raise RuntimeError(
            f"{binary} does not execute even after re-inoding it; reinstall with"
            " cargo install --path . --force"
        )
    print(
        f"ccr-rust launcher: re-inoded {target} after a failed exec probe",
        file=sys.stderr,
    )


def serve(config_path: Path, arguments: list[str], root: Path = ROOT) -> None:
    # Preflight before any side effect: a missing binary or an unresolvable
    # credential must not leave the consumer config rewritten for a failed
    # launch.
    binary = installed_binary()
    if binary is None:
        raise FileNotFoundError(
            "ccr-rust not found; set CCR_TEST_BINARY or CARGO_HOME, install with"
            " cargo install --path . --force, or put ccr-rust on PATH"
        )
    ensure_binary_executes(binary)
    policy = load_policy(root)
    on_disk = read_json(config_path)
    if (
        config_path.parent.resolve() == root.resolve()
        and config_path.name in policy["consumers"]
    ):
        config = derive(on_disk, policy, config_path.name)
        # A missing credentials file is acceptable when every referenced variable
        # is already inherited; values are resolved before the rewrite so a
        # failed launch cannot leave the consumer config updated but unserved.
        # Credential injection stays scoped to registered consumers so an
        # arbitrary --config cannot pull runtime credentials into its environment.
        credentials = root / "runtime-credentials.json"
        env = credential_environment(
            config, credentials if credentials.is_file() else None
        )
        if config != on_disk:
            if should_recovery_snapshot(root):
                recovery_pre_snapshot("pre-serve")
            atomic_json(config_path, config)
    else:
        env = os.environ.copy()
    os.execve(str(binary), [str(binary), "--config", str(config_path), *arguments], env)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("sync", "check", "preflight"))
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument(
        "--json", action="store_true", help="Print machine-readable results"
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=15.0,
        help="Per-provider credential probe timeout in seconds (default: 15)",
    )
    args = parser.parse_args(argv)
    try:
        if args.command == "preflight":
            result = preflight(args.root, args.timeout)
            if args.json:
                print(json.dumps(result))
            else:
                for entry in result["providers"]:
                    mark = "ok" if entry["ok"] else "FAILED"
                    print(f"{entry['provider']}: {mark} {entry.get('detail', '')}")
            return 0 if result["ok"] else 1
        result = sync(args.root, check=args.command == "check")
    except (OSError, ValueError, KeyError, TypeError) as exc:
        print(f"Fallback policy error: {exc}", file=sys.stderr)
        return 2
    if args.json:
        print(json.dumps(result))
    else:
        for name, routes in result["consumers"].items():
            print(f"{name}: {' -> '.join(routes)}")
        print(
            f"{'Drifted' if args.command == 'check' else 'Updated'}: {len(result['changed'])}"
        )
        for name, status in result["validation"].items():
            print(f"Validate {name}: {status}")
        for name, status in result["health"].items():
            print(f"Health {name}: {status}")
        for stale in result["stale_staging"]:
            print(f"Stale staging file (delete manually): {stale}")
    return int(args.command == "check" and bool(result["changed"]))


if __name__ == "__main__":
    sys.exit(main())
