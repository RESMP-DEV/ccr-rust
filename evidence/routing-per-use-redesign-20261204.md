# Per-use routing redesign (2026-12-04)

## Verdict

- **Live.** The shared chain and the consumer primaries were reordered for per-use routing, `minimax,MiniMax-M3.1-Flash` was removed entirely, and all four listeners were restarted with health true.
- **Shared chain, in order:** `gemini-api,gemini-4-hydrogen`, `minimax,MiniMax-M4`, `zai,glm-5.3-flash`, `zai,glm-5.4`, `strata-b550,qwen3.8-flash-next-coder`, `local27,qwen3.8-27b-mxfp4`.
- **Consumer primaries:** `config.json`, `config-auth.json`, and `ocr-reviewers.json` keep `zai,glm-5.4`; `glm-workers.json` uses `minimax,MiniMax-M4`.
- **Worker additional route:** `glm-workers.json` carries `zai,glm-5.3-flash` as its only additional route, behind its MiniMax M4 primary.
- **Policy integrity pin:** `537b1c74474a4560fcc8fd12fc3f6de57c07db1d2be3d62bfa2457615a427a84`.

## Design

| Element | Value |
|---|---|
| Shared chain order | Gemini 4 Hydrogen, MiniMax M4, Z.AI GLM-5.3-Flash, Z.AI GLM-5.4, B550 Strata Coder, local27 |
| Main / auth / OCR primary | `zai,glm-5.4` |
| Worker primary | `minimax,MiniMax-M4` |
| Worker additional route | `zai,glm-5.3-flash` |
| Removed | `minimax,MiniMax-M3.1-Flash` from every route and from the `minimax` provider's model list |
| `minimax` `modelMap` | `MiniMax-M3.1-Flash` to `MiniMax-M4`, because dispatch matches provider names rather than model membership |
| `zai` `modelMap` | No longer rewrites `glm-5.3-flash`, so that model is a real route; `glm-5.3` and `glm-5.3-flashx` still map onto `glm-5.4` |
| `minimax` `models` | `["MiniMax-M4"]` |

## Source change

Observed in `scripts/ccr_fallback_policy.py` on 2026-12-04; line numbers are as read, not a reviewed diff.

| Symbol | Lines | State |
|---|---|---|
| `MACHINE_ROUTE_CHAIN` | 28-68 | Six-route chain in the order above |
| `MACHINE_CONSUMERS` | 69-82 | Per-use primaries |
| `MACHINE_CONSUMER_ADDITIONAL_ROUTES` | 87-91 | `glm-workers.json` gains `zai,glm-5.3-flash` |
| `MACHINE_SHARED_PROVIDERS["zai"]["modelMap"]` | 135-138 | `glm-5.3` and `glm-5.3-flashx` only |
| `MACHINE_SHARED_PROVIDERS["minimax"]` | 320-348 | `modelMap` on `MiniMax-M3.1-Flash`, `models` is `["MiniMax-M4"]` |
| `MACHINE_POLICY_INTEGRITY_SHA256` | 367-376 | `537b1c74474a4560fcc8fd12fc3f6de57c07db1d2be3d62bfa2457615a427a84` |

## Commands and exit codes

| Command | Exit | Result |
|---|---:|---|
| `uv run --no-project python -m unittest discover -s scripts -p 'test_ccr_fallback_*.py'` | 0 | 52 tests OK |
| `uv run --no-project ruff check scripts/ccr_fallback_policy.py scripts/test_ccr_fallback_policy.py` | 0 | All checks passed |
| `uv run --no-project python scripts/ccr_fallback_policy.py preflight --json` | 0 | No failures |
| `uv run --no-project python scripts/ccr_fallback_policy.py sync --json` | not recorded | All four consumers changed |
| `uv run --no-project python scripts/ccr_fallback_policy.py check --json` | not recorded | `changed: []` |
| `ccr-service-restart <main\|worker\|auth\|ocr> --wait 5m` | not recorded | All four listeners reported health true |

## Live served-model proof

| Probe | Served model |
|---|---|
| Port 3457, worker route | `MiniMax-M4` |
| Port 3456, `zai,glm-5.3-flash` | `glm-5.3-flash` |
| Explicit `minimax,MiniMax-M3.1-Flash` pin | `MiniMax-M4` |

## Dispatch-level M3-family guard (2026-12-04)

| Element | Value |
|---|---|
| Guard | `canonical_model_name` in `src/router/dispatch.rs`: an M3-family request resolves to `MiniMax-M3.1-Flash` only when the provider lists that id in `models`; otherwise it resolves to the provider's first configured model, or to the requested name when the provider has no models |
| Precedence | A provider-level `modelMap` resolves first and wins over the guard, so the governed `minimax` `modelMap` still rewrites the exact `MiniMax-M3.1-Flash` id onto `MiniMax-M4` |
| Hole closed | `MiniMax-M3`, `minimax-m3`, `MiniMax-M3.1`, and `MiniMax-M3.1-Flash-Preview` no longer serve `MiniMax-M3.1-Flash` |
| Test split | The dispatch canonicalization tests moved to `src/router/dispatch/tests.rs`, declared from `src/router/dispatch.rs` as `mod canonicalization_tests` with `#[path = "dispatch/tests.rs"]` |
| `src/router/dispatch.rs` size | 1818 nonblank lines |
| SLOC ratchet | Total re-pinned to 47288 in `scripts/check_sloc.py`, with a dated 2026-12-04 comment naming the M3-family guard and the test split |
| Quality matrix | All 12 checks pass; the command exit code is not recorded in this artifact |

### Alias probes on the new binary

Every probe below was served through the main listener on port 3456.

| Probe | Served model |
|---|---|
| `MiniMax-M3` | `MiniMax-M4` |
| `minimax-m3` | `MiniMax-M4` |
| `MiniMax-M3.1` | `MiniMax-M4` |
| `MiniMax-M3.1-Flash-Preview` | `MiniMax-M4` |
| `MiniMax-M4` | `MiniMax-M4` |
| `zai,glm-5.3-flash` | `glm-5.3-flash` |

## Quota readings

| Reading | Value |
|---|---|
| MiniMax 5-hour window | 16 percent remaining at 04:17Z |
| MiniMax weekly window | 91 percent remaining |
| MiniMax 5-hour reset | 05:00Z |
| Z.AI GLM-5.3-Flash credit rate | One quarter of the GLM-5.4 rate until 2026-12-24, one half after, per `docs.z.ai/devpack/overview` |
| Z.AI pool | Shared by GLM-5.3-Flash and GLM-5.4; the lower multiplier is not separate quota |

## Dated checkpoint

| Element | Value |
|---|---|
| Checkpoint date | 2026-12-24 |
| Trigger | The Z.AI GLM-5.3-Flash credit rate switches from one quarter to one half of the GLM-5.4 rate, on the same shared pool |
| Decision | No hard stop: the `zai,glm-5.3-flash` shared-chain entry and the `glm-workers.json` additional route both stay in place |
| Re-examination condition | Re-examine both seats on 2026-12-24 and keep them unless that re-examination says otherwise; half the GLM-5.4 rate is still expected to be worth it |
| Scope | Comment and documentation only; no route, pin, provider definition, code, or test change |

Recorded 2026-12-04. The checkpoint is a review date, not a scheduled removal,
and nothing here removes or reorders a route.

## Documentation updated in the same change

| Path | Change |
|---|---|
| `docs/shared-fallback-policy.md` | New chain, per-consumer primaries, worker additional route, M3.1-Flash removal, both `modelMap` behaviours, and the dispatch-level M3-family guard alongside the `modelMap` |
| `docs/minimax.md` | Only `MiniMax-M4` routed and advertised, M3.1-Flash removed, `modelMap` rewrite of an explicit M3.1 pin, and the dispatch-level M3-family guard for every other M3-family name |
| `docs/switching-plans.md` | `zai,glm-5.3-flash` as a real route, FlashX not on the plan, credit-multiplier mechanics |
| `CHANGELOG.md` | `Unreleased` entry for the per-use redesign, extended with the dispatch-level M3-family guard and the dispatch test split |

## Non-claims

- No credential values, lengths, or fingerprints appear in this artifact.
- The served-model proofs cover the probes listed in the two proof tables; no throughput, latency, or output-quality benchmark is claimed, and no further client tool round trip is asserted.
- The MiniMax quota figures are point-in-time readings, not reserved capacity.
- The Z.AI credit multipliers are provider-published rates read from `docs.z.ai/devpack/overview`, not a measurement made here.
- M4 reasoning-tier tuning is deferred until after the MiniMax reset; no tuning result is claimed.
- The `minimax` `modelMap` key is the exact `MiniMax-M3.1-Flash` id; the four other M3-family aliases were probed only through the main listener on port 3456, and the guard's branch for a provider that configures no models was not probed live.
- The ocr listener never went idle for a restart onto the binary that carries the dispatch-level M3-family guard, so it still runs the previous binary; worker, main, and auth run the new binary. The restart pass recorded earlier in this artifact is the per-use redesign pass, not this follow-up binary, and no ocr-lane served-model probe for the guard is claimed.
- The dispatch guard, the test split, the 1818 nonblank-line count, and the 47288 SLOC pin are recorded here as read from source; this artifact does not re-run the Rust tests or the quality matrix.
- Exit codes for `sync`, `check`, and the four listener restarts were not recorded; only their results are stated. Their command spellings are the repository's documented forms.
- The documentation updates describe the redesign and do not re-verify the live listeners.
