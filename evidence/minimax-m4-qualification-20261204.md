# MiniMax M4 fallback qualification (2026-12-04)

## Verdict

- **Live.** `minimax,MiniMax-M4` is served through ports 3457 and 3456 as the first shared fallback tier, ahead of `minimax,MiniMax-M3.1-Flash`, which stays second as the cheaper fallback.
- **Effective chain:** Z.AI `glm-5.4` primary, MiniMax `MiniMax-M4`, MiniMax `MiniMax-M3.1-Flash`, Gemini `gemini-4-hydrogen`, Strata `qwen3.8-flash-next-coder`, local27 `qwen3.8-27b-mxfp4`. DeepSeek and Meta are registered but unrouted.
- **Provider shape unchanged:** Anthropic-compatible `https://api.minimax.io/anthropic/v1`, `protocol: "anthropic"`, `auth_header: "authorization"`, and the explicit `minimax` transformer.
- **Model facts:** `MiniMax-M4`, 1M context, maximum output 262144 with 131072 recommended, adaptive thinking required and cannot be disabled. Only the M3 family is canonicalized; M4 keeps its own ID.

## Credentials (fingerprint only, no values)

| Registry | Variable | Length | SHA-256 | Live result |
|---|---|---:|---|---|
| `/Users/kearm/.claude-code-router/runtime-credentials.json` | `CCR_MINIMAX_API_KEY` | 125 | `645fd9b8a2739a0e3d0ddcdb89a683d4b22d5e8bed672286dbf726c27cf410ae` | Authenticates the MiniMax Anthropic-compatible endpoint; value never printed |

The credential value is not recorded in this artifact. The length and SHA-256
fingerprint identify the credential without reproducing it.

## Source change

| Location | Change |
|---|---|
| `scripts/ccr_fallback_policy.py` `MACHINE_ROUTE_CHAIN` (lines 53-55) | Added `minimax,MiniMax-M4` before `minimax,MiniMax-M3.1-Flash` |
| `scripts/ccr_fallback_policy.py` `MACHINE_SHARED_PROVIDERS["minimax"]["models"]` (line 355) | `["MiniMax-M4", "MiniMax-M3.1-Flash"]` |
| `scripts/ccr_fallback_policy.py` `MACHINE_POLICY_INTEGRITY_SHA256` (line 393) | `f593de8ec81cf2e89904f8dda648d411c066f6d0707615063cf8c5a53df472c3` |

## Provider shape

| Field | Value |
|---|---|
| `name` | `minimax` |
| `api_base_url` | `https://api.minimax.io/anthropic/v1` (unchanged) |
| `protocol` | `anthropic` |
| `auth_header` | `authorization` |
| `models` | `["MiniMax-M4", "MiniMax-M3.1-Flash"]` |
| `transformer` | `{"use": ["minimax"]}` |

## Model facts

| Property | Value |
|---|---|
| Model ID | `MiniMax-M4` |
| Context window | 1M tokens |
| Maximum output | 262144 tokens |
| Recommended output | 131072 tokens |
| Adaptive thinking | Required; cannot be disabled |
| Canonicalization | Only the M3 family is rewritten to `MiniMax-M3.1-Flash`; `MiniMax-M4` keeps its own ID |

## Live verification

| Listener | `x-ccr-tier` | Served model |
|---|---|---|
| `127.0.0.1:3457` | `minimax` | `MiniMax-M4` |
| `127.0.0.1:3456` | `minimax` | `MiniMax-M4` |

A real tool round trip through the live route passed.

## Token and quota measurements

| Measurement | Value |
|---|---|
| Batch size | 10 requests |
| Input tokens | 526 |
| Output tokens | 12000 |
| Cache-read tokens | 1664 |
| Plan 5-hour window before | 82% remaining |
| Plan 5-hour window after | 80% remaining |
| Weekly window before and after | 98% remaining |
| Quota surface | `GET /v1/token_plan/remains` |
| Plan cost model | Flat-rate; zero marginal dollar cost inside quota |

The `mmx` quota surface is `GET /v1/token_plan/remains`. The plan is
flat-rate, so requests inside quota have zero marginal dollar cost.

## Judgment-lane headroom

`agy usage` reported Gemini Models at 44% weekly and 86% five-hour remaining,
and Claude and GPT at 0% weekly until `2026-12-10T05:55:01Z`. These are
point-in-time readings, not reserved capacity.

## Commands and exit codes

| Command | Exit | Result |
|---|---:|---|
| `uv run --no-project python -m unittest discover -s scripts -p 'test_ccr_fallback_*.py'` | 0 | 51 tests OK |
| `uv run --no-project ruff check scripts/ccr_fallback_policy.py scripts/test_ccr_fallback_policy.py` | 0 | All checks passed |

## Non-claims

- This evidence covers the two live listeners probed, 3457 and 3456; it does
  not assert a fresh restart or a full four-consumer sync in this artifact.
- A 10-request batch is a point-in-time sample, not a throughput or latency
  benchmark.
- The 5-hour and weekly quota percentages are plan-level windows, not
  per-request token accounting.
- The Antigravity usage values are a point-in-time reading and do not reserve
  judgment-lane capacity.
- The credential value is not recorded; only its length and SHA-256
  fingerprint appear here.
- M4 output quality, long-context behavior at 1M, and behavior at the 262144
  maximum output were not measured in this qualification.
