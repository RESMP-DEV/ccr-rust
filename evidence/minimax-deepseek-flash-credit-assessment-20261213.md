# MiniMax plan: DeepSeek-Flash quota utilization by regime, and the M4 / M3.1-Flash replacement question (2026-12-13)

## Verdict

- **Served.** The Token Plan key serves `DeepSeek-Flash`, MiniMax's id for DeepSeek V4.1 Flash, on both API surfaces. It draws on the same 5-hour and weekly quota as the MiniMax models.
- **Regimes differ per model.** MiniMax's off-peak page gives DeepSeek V4.1 Flash its own off-peak hours, wider than the MiniMax models' hours, so utilization has to be measured per model and per regime.
- **Baseline (API traffic, 2026-12-06 to 2026-12-13).** One 5-hour window holds $11.38 of M3.1-Flash list price or $3.29 of M4 list price. Off-peak drained the same as on-peak within error (ratio 1.07).
- **DeepSeek-Flash drain: not measured in this artifact.** The scripts are staged and the measurement was handed off; see "Pending".
- **Quality.** On independent benchmarks V4.1 Flash 1017 leads M3.1-Flash on agentic work and trails M4 clearly, so "better than both" holds against M3.1-Flash only.

## What the plan key serves (live, 2026-12-13 about 09:15Z)

`GET https://api.minimax.io/v1/models` and `GET /anthropic/v1/models` with the plan key both return `DeepSeek-Flash` (owned_by `minimax`, created 1796021995 = 2026-11-30T06:59:55Z), `MiniMax-M4` (created 2026-12-03T05:45:20Z), `MiniMax-M3.1-Flash`, `MiniMax-M3`, and the retired M2.x ids.

| Probe | Result |
|---|---|
| `DeepSeek-V4.1-Flash`, `deepseek-v4.1-flash`, `DeepSeek-V4.1-Flash-1017`, `deepseek-v4.1-flash-1017`, `deepseek-ai/DeepSeek-V4.1-Flash` | HTTP 400, code 2013 "unknown model" |
| `deepseek-v4.1-flash-9999` (negative control) | HTTP 400, code 2013 "unknown model" |
| `DeepSeek-Flash`, `MiniMax-M4`, `MiniMax-M3.1-Flash` at 0% window | HTTP 429, code 2056 "Token Plan usage limit reached" |

No MiniMax page states which checkpoint `DeepSeek-Flash` points at or its price. The id is undated, so the checkpoint can move without notice.

## Published off-peak schedule (fetched 2026-12-13)

Source: `https://platform.minimax.io/docs/m-plan/off-peak-offer` (page last modified 2026-12-13T07:46Z). All times PST. Usage is documented to count at 0.5 times the normal rate.

| Model | Off-peak hours |
|---|---|
| MiniMax language models | Daily, 7:00 AM to 5:00 PM |
| DeepSeek V4.1 Flash | Monday to Thursday 2:00 AM to 5:00 PM; Sunday to Thursday 8:00 PM to 10:00 PM; plus Friday 2:00 AM to Sunday 5:00 PM and Chinese public holidays |

The same page says the offer is "available only in MiniMax Code" and covers Token Plan subscribers' subscription usage. `https://platform.minimax.io/docs/m-plan/token-plan-notice` lists "LLM: DeepSeek V4.1 Flash: Available" on Token Plan and "Available; no 5-hour limit" on M Plan. The pricing overview, model list, models FAQ, and Anthropic API reference name no DeepSeek model.

## Plan utilization by regime (5,310 quota snapshots, 2026-12-06 14:44 to 2026-12-13 01:10 PST)

| Regime | Windows | Mean used | Median used | Run to empty |
|---|---:|---:|---:|---:|
| On-peak for MiniMax models | 20 | 77.7% | 93% | 9 |
| Off-peak for MiniMax models | 13 | 24.8% | 11% | 1 |

Quota windows end at 02:00, 07:00, 12:00, 16:00 (a 4-hour window), and 21:00 PST. Weekly remaining fell to 24% on 2026-12-10 before a reset card was used. Three windows lost 10 to 16 points with no router traffic on the key (Dec 7 12:00, Dec 11 07:00, Dec 12 12:00), so another consumer shares the plan.

## Drain per token from existing router traffic

Method: `analyze_logs.py` buckets every MiniMax request from the three listener logs into MiniMax's own windows; `fit_budget.py` and `regimes.py` regress window points used on list-priced tokens.

| Fit | Windows | M3.1-Flash window | M4 window | Error |
|---|---:|---:|---:|---:|
| Two coefficients, all non-exhausted windows | 22 | $11.17 | $3.52 | 8.26 points |
| Same, outliers excluded | 20 of 21 | $11.38 | $3.29 | 4.4 points |
| One coefficient per regime (M3.1-Flash list) | 13 | off-peak $10.89, on-peak $11.61 | off-peak $3.15, on-peak $3.36 | ratio 1.07 |

List prices used: M3.1-Flash $0.15 uncached input, $0.015 cached, $0.60 output; M4 $0.80, $0.05, $3.10 per million. Points of one 5-hour window per million tokens, from the outlier-excluded fit:

| Model | Uncached input | Cached input | Output |
|---|---:|---:|---:|
| MiniMax-M3.1-Flash | 1.32 | 0.13 | 5.27 |
| MiniMax-M4 | 24.3 | 1.52 | 94.2 |

The split across token types assumes each model drains in proportion to its list price; the fit supports that on average but cannot separate the three.

## Traffic by served model (router logs, 2026-12-04 to 2026-12-13 01:15 PST, 42,497 requests)

| Model | Requests | Uncached M | Cached M | Output M | List $ |
|---|---:|---:|---:|---:|---:|
| MiniMax-M3.1-Flash | 40,722 | 578.2 | 3,726.8 | 46.0 | 170.23 |
| MiniMax-M4 | 1,775 | 28.0 | 83.6 | 1.36 | 30.76 |

At these rates an average M3.1-Flash request costs 0.04 window points and an average M4 request 0.53.

## Capability evidence (independent, fetched 2026-12-13)

| Measure | MiniMax-M4 | DeepSeek V4.1 Flash 1017 | MiniMax-M3.1-Flash |
|---|---:|---:|---:|
| Artificial Analysis Intelligence Index v5.0.2 | 47 | 32 | 29 |
| Terminal-Bench 4.1 | 56.1% | 32.3% | 25.8% |
| HLE-Diamond | 43.7% | 25.3% | 28.1% |
| tau2-bench airline (OpenRouter, last run 2026-11-20) | absent | 73.3% | 66.7% |
| Output speed | 76 tok/s | 203 tok/s | 126 tok/s |
| Time to first answer token, max effort | 112.06 s | 34.58 s | 51.56 s |
| List price per million, input / output | $0.80 / $3.10 | $0.30 / $1.20 | $0.15 / $0.60 |

Sources: `artificialanalysis.ai/models/minimax-m4`, `.../deepseek-v4-1-flash-1017`, `.../minimax-m3-1-flash`; `openrouter.ai/benchmarks/tau2-bench-airline`. The undated V4.1 Flash scores 74.9% on tau2.

## Local worker outcomes (not like-for-like)

| Route | Window | Runs | Completed |
|---|---|---:|---:|
| `minimax,MiniMax-M3.1-Flash` | 60 days | 1,972 | 78.1% |
| `minimax,MiniMax-M4` | 60 days | 51 | 62.7% |
| `qoder,DeepSeek-Flash` | 60 days | 382 | 93.5% |
| `minimax,MiniMax-M3.1-Flash` | since Dec 4 | 1,013 | 80.5% |
| Read-only runs, Oct 24 to Nov 26, `qoder,DeepSeek-Flash` | same period | 335 | 92.5% |
| Read-only runs, same period, `minimax,MiniMax-M3.1-Flash` | same period | 421 | 78.1% |

The Qoder lane is a different harness with a different failure definition.

## Router compatibility (not tested)

The `minimax` transformer's unknown-model branch injects `thinking: {type: adaptive}` and `reasoning_split: true`; whether MiniMax's endpoint accepts those for `DeepSeek-Flash` is unverified. A throwaway config and test are staged (`probe-config.json`, `e2e_ccr.py`, port 3497, no Redis block) and were not run. A tier gate's `windowOverrides` can set UTC-hour limits per tier, which is the existing knob for a split schedule.

## Pending

`DeepSeek-Flash` drain per token, off-peak and on-peak, with router-traffic correction. Staged in `build/reports/minimax-credit-audit-20261213/`: `measure_credits.py`, `contamination.py`, `probe_identity.py`, all compile-checked and never run live.

## Commands and exit codes

| Command | Exit |
|---|---:|
| `python3 build/reports/minimax-credit-audit-20261213/analyze_logs.py` | 0 |
| `python3 build/reports/minimax-credit-audit-20261213/fit_budget.py` | 0 |
| `python3 build/reports/minimax-credit-audit-20261213/regimes.py` | 0 |
| `python3 -I build/reports/minimax-credit-audit-20261213/route_outcomes.py --runs-dir ~/.cache/ccr-worker-runs --days 60 --since 2026-12-04 --json-out build/reports/minimax-credit-audit-20261213/route_outcomes.json` | 0 |
| `python3 build/reports/minimax-credit-audit-20261213/probe_models.py` | 0 |
| `python3 build/reports/minimax-credit-audit-20261213/probe_models.py DeepSeek-Flash` | 0 |
| `ccr-rust --config build/reports/minimax-credit-audit-20261213/probe-config.json validate` | 0 |

Outputs: `windows.txt`, `windows.json`, `fit.txt`, `regimes.txt`, `probe-1.txt`, `probe-2.txt`, `route_outcomes.txt`, `route_outcomes.json` in the same directory.

## Non-claims

- Does not state which DeepSeek checkpoint MiniMax serves.
- Does not measure `DeepSeek-Flash` drain, latency, tool reliability, or behavior through the router.
- Does not establish whether the off-peak discount applies to API traffic for any model; it only shows none in four off-peak windows for the MiniMax models.
- The off-peak fit rests on four windows with meaningful traffic, three of them the 4-hour window.
- Does not attribute the quota consumed with no router traffic.
- Does not change routing policy, provider configuration, or any listener.
