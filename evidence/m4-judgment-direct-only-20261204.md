# MiniMax M4 direct-only judgment seat & GLM-5.3-Flash / GLM-5.4 worker breakover (2026-12-04)

## Verdict

- **Live.** `minimax,MiniMax-M4` left the automatic shared fallback chain and the `glm-workers.json` primary to become a direct-only first judgment seat on `config.json`, `config-auth.json`, and `glm-workers.json`.
- **Five-route shared chain:** `zai,glm-5.3-flash`, `minimax,MiniMax-M3.1-Flash`, `zai,glm-5.4`, `gemini-api,gemini-4-hydrogen` (last cloud fallback before local, because Hydrogen is paid per query), `local27,qwen3.8-27b-mxfp4`.
- **Consumer primaries & M4 placement:**
  - `config.json` and `config-auth.json`: `zai,glm-5.4` → `zai,glm-5.3-flash` → `minimax,MiniMax-M4` → `minimax,MiniMax-M3.1-Flash` → `gemini-api,gemini-4-hydrogen` → `local27,qwen3.8-27b-mxfp4` (M4 sits behind both Z.AI tiers via `additional_routes` so primary sessions fall over to M4 only when Z.AI is out; explicit/strict M4 pins also resolve).
  - `glm-workers.json`: `minimax,MiniMax-M3.1-Flash` → `zai,glm-5.3-flash` → `zai,glm-5.4` → `gemini-api,gemini-4-hydrogen` → `local27,qwen3.8-27b-mxfp4` (`minimax,MiniMax-M4` kept in `direct_routes` only, never in worker `Router.tiers`).
  - `ocr-reviewers.json`: `zai,glm-5.4` → `zai,glm-5.3-flash` → `minimax,MiniMax-M3.1-Flash` → `gemini-api,gemini-4-hydrogen` → `local27,qwen3.8-27b-mxfp4` (no `MiniMax-M4`).
- **Policy integrity pin:** `953d910ae92d9e39f9f6fff88b1029851c58c971d605bb67f36f296bd027c56b`.
- **Bug fixed during verification:** `derive()` in `scripts/ccr_fallback_policy.py` used `derived_aliases.setdefault("ccr-primary", primary)`, leaving stale `ccr-primary` aliases pinned to a previous primary when rotating between two active tiers; changed to `derived_aliases["ccr-primary"] = primary` with a regression test.

## Rationale (measured 2026-12-04 UTC)

- Live probe `GET https://platform.minimax.io/backend/account/token_plan/remains_percent` (09:45Z) showed legacy Token Plan Max at **100%** of its 5-hour window (`status: 2`) and **20%** of its weekly window (`79%` remaining).
- Correlating CCR per-request token logs (`~/.claude-code-router/logs/service.stderr.log`, `glm-workers.stderr.log`) with official MiniMax-M4 list prices (`$0.80/M` uncached input, `$0.05/M` cache read, `$3.10/M` output) across three independent 2026-12-04 intervals (`03:36–04:17Z`, `04:17–04:40Z`, `05:00–05:42:35Z`) calibrated the account's M4 budget at **~$3.20 list-USD per 5-hour window** (`$3.19` exhausted 0%→100% in 39.7 minutes on 335 worker requests) and **~$32 list-USD per week**.
- On `main` (`service.stderr.log`, Dec 3–4, `n=2,277`), p50 context is `273K` tokens (`$0.0167` p50 / `$0.0216` mean M4-list per turn), so active 5h main blocks (`$10.35–$25.07`) exceed the 5h M4 window by 3.2×–7.8×.
- Removing M4 from parallel workers and automatic fallback preserves `~$3.20/5h` (`~$32/wk`) for bounded judgment calls (~30–100 calls/5h, ~300–1,000/wk), while Z.AI Legacy V1 Max (`28,000` credits/5h, no weekly cap, `0.5×` off-peak outside Mon–Fri `06:00–10:00Z`) accommodates `main` on `glm-5.4` plus workers on `glm-5.3-flash` (`0.25×` until 2026-12-24, `0.50×` after) / `glm-5.4` difficulty breakover.

## Changes

| Path | Change |
|---|---|
| `scripts/ccr_fallback_policy.py` | Four-route `MACHINE_ROUTE_CHAIN` (removed `minimax,MiniMax-M4`); `glm-workers.json` primary `zai,glm-5.3-flash`; `MACHINE_CONSUMER_ADDITIONAL_ROUTES = {}`; added `minimax,MiniMax-M4` to `MACHINE_CONSUMER_DIRECT_ROUTES` for `config.json`, `config-auth.json`, `glm-workers.json`; updated `MACHINE_POLICY_INTEGRITY_SHA256` to `d76046c25c14ce6934ad77793459161dfe07960908f7f485d1fc59310eb1f95e` |
| `scripts/test_ccr_fallback_policy.py` | Updated machine-policy and derived-tier assertions for the four-route chain, `glm-5.3-flash` worker primary, and direct-only `minimax,MiniMax-M4` judgment seat |
| `docs/shared-fallback-policy.md`, `docs/switching-plans.md`, `docs/minimax.md`, `CHANGELOG.md` | Documented four-route chain, `glm-5.3-flash` worker primary, and direct-only `minimax,MiniMax-M4` judgment seat |
| `~/.local/share/ccr-routing/ccr_fallback_policy.py` | Deployed updated policy module (backup `.bak-20261204-pre-m4-direct`), cleared stale `__pycache__` bytecode |
| `~/.claude-code-router/fallback-policy.json` | Aligned policy JSON (backup `.bak-20261204-pre-m4-direct`) and synced all four consumer configs |
| `~/.codex/ccr-live-model-catalog.json` | Synced via `ccr-catalog-sync` (added `zai,glm-5.3-flash`, `minimax,MiniMax-M4`, `gemini-api,gemini-4-hydrogen`) |

## Verification commands and exit codes

| Command | Exit | Result |
|---|---:|---|
| `uv run --no-project python -m unittest discover -s scripts -p 'test_ccr_fallback_*.py'` | 0 | `Ran 52 tests ... OK` |
| `uv run --no-project ruff check scripts/ccr_fallback_policy.py scripts/test_ccr_fallback_policy.py` | 0 | `All checks passed!` |
| `uv run --no-project ruff format --check scripts/ccr_fallback_policy.py scripts/test_ccr_fallback_policy.py` | 0 | `2 files already formatted` |
| `uv run --no-project python -m unittest scripts/test_worker_delegation_docs.py` | 0 | `Ran 25 tests ... OK` |
| `uv run --no-project python scripts/ccr_fallback_policy.py --root ~/.claude-code-router preflight --json` | 0 | `ok: true` (7/7 routed+direct providers HTTP 200) |
| `uv run --no-project python scripts/ccr_fallback_policy.py --root ~/.claude-code-router sync --json` | 0 | All 4 consumers synced, `stale_staging: []` |
| `uv run --no-project python scripts/ccr_fallback_policy.py --root ~/.claude-code-router check --json` | 0 | `changed: []` |
| `CCR_ALLOW_UNEXPANDED_CREDENTIALS=true ccr-rust --config ~/.claude-code-router/<consumer> validate` (all 4) | 0 | All 4 valid, 4 tiers each |
| `ccr-service-restart worker --wait 5m --json` | 0 | pid `15380 -> ... -> 95571`, `health_ok: true` |
| `ccr-service-restart main --wait 5m --json` | 0 | pid `15487 -> ... -> 132`, `health_ok: true` |
| `ccr-service-restart auth --wait 5m --json` | 0 | pid `15609 -> ... -> 320`, `health_ok: true` |
| `ccr-service-restart ocr --wait 5m --json` | 0 | pid `15726 -> ... -> 94116`, `health_ok: true` |
| `ccr-catalog-sync` | 0 | `applied: true, ok: true` (snapshot `20261204T025352-0800-01`) |

## Live served-model proof (post-restart)

| Probe | Port | HTTP | `x-ccr-tier` | `x-ccr-strict-model` | Served model |
|---|---:|---:|---|---|---|
| `ccr-primary` (worker default) | 3457 | 200 | `minimax` | — | `MiniMax-M3.1-Flash` |
| `minimax,MiniMax-M3.1-Flash` (worker explicit) | 3457 | 200 | `minimax` | — | `MiniMax-M3.1-Flash` |
| `zai,glm-5.3-flash` (worker Z.AI flash) | 3457 | 200 | `zai` | — | `glm-5.3-flash` |
| `zai,glm-5.4` (worker hard escalation) | 3457 | 200 | `zai` | — | `glm-5.4` |
| `strict:minimax,MiniMax-M4` (worker judgment) | 3457 | 200 | `minimax` | `true` | `MiniMax-M4` |
| `ccr-primary` (main default) | 3456 | 200 | `zai` | — | `glm-5.4` |
| `strict:minimax,MiniMax-M4` (main judgment) | 3456 | 200 | `minimax` | `true` | `MiniMax-M4` |

## Non-claims

- No Rust source code was edited and no binary rebuild was performed; `ccr-rust` already carried `strict_model` and the M3-family dispatch guard.
- Pre-existing dirty edits in `AGENTS.md`, `docs/worker-inspection.md`, and `scripts/test_worker_delegation_docs.py` were preserved untouched and not committed.
- `ccr-catalog-sync --check` still returns exit 1 after syncing because `ccr_codex_catalog.py` retains `glm-5.3-flash` and `zai,glm-5.3-flash` in its retired-slug list from the 2026-11-23 cutover; both slugs were added to `~/.codex/ccr-live-model-catalog.json`, and updating `ccr_codex_catalog.py` was left out of scope.
- `holo4,holo4-35b-a3b` was left unchanged as a direct-only route; Qwen 4 35B is not yet installed/registered.
- Live multi-tier failover under a real 429 was not exercised in this pass.

## 2026-12-05 Addendum
- The header and changes table above record different historical pins (`953d910a...` and `d76046c2...`); both predate the M4 promotion. The current live integrity pin is `e620d19b0f4d8a5dfd84a1b82da80cbbc8fbd733cb7db016d6f657ce53b2f1f0`.
- The final shared-chain crawl-back is now the resident `local35` Qwen4-35B-A3B server on `127.0.0.1:8082`, replacing `local27`; the 27B provider stays registered for explicit pins.
