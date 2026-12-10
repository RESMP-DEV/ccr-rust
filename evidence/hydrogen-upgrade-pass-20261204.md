# 2026-12-04 Antigravity Hydrogen Sub-Agent Anchoring + CCR Phase 1 & Phase 2 Upgrade Pass

- **Date:** 2026-12-04 (PST) / 2026-12-05T01:00Z
- **Orchestrator:** Gemini 4 Neon (High) in Antigravity (`agy` 1.5.18)
- **Sub-agents (Gemini 4 Hydrogen, empirically verified `gemini-4-hydrogen-tiered-high` via `Model: "flash"`):**
  - Read-only audits: `1d36fcb4` (Phase 1), `adbd992a` (Phase 2), `322208f0` (Phase 3 IR plan)
  - Disjoint parallel implementation: `ba405b4f` (Phase 1 Rust), `18312bae` (Phase 2 Rust), `929c406c` (Phase 2 Python policy)
- **Repository:** `/Users/kearm/ccr-rust` (branch `cleanup/20261203`; pre-existing dirty files `AGENTS.md`, `docs/worker-inspection.md`, `scripts/test_worker_delegation_docs.py` preserved untouched)
- **Installed binary:** `/Users/kearm/.cargo/bin/ccr-rust` (SHA-256 `5ea4ebab706199136ee28dc801f8fbebeb1e69aa38e87ef94bb6adbd2612256a`)
- **Live policy SHA-256:** `7a378fffe789ee1d1c68d36f7071a95d5f6b46ea8ff1998dc4f855a7119fee81`

## What Changed

### 1. Anchored Gemini 4 Hydrogen as Primary Antigravity Sub-Agent Driver
- Empirically verified from SQLite `gen_metadata` in `~/.gemini/antigravity-cli/conversations/1d36fcb4-73de-4950-ab1a-89eaec4e4152.db` that `invoke_subagent(..., Model="flash")` resolves to `gemini-4-hydrogen-tiered-high` (`MODEL_PLACEHOLDER_M530`), while headless `agy --model gemini-4-hydrogen-high` (`27a0e753...`) resolves to `gemini-4-hydrogen-high` (`MODEL_PLACEHOLDER_M525`), and custom agent frontmatter `model: flash` applies only to subagent invocations (direct `--agent` main runs inherit `settings.json` unless `--model` is passed).
- Created global custom Antigravity agents `~/.gemini/config/agents/hydrogen-worker.md` and `~/.gemini/config/agents/hydrogen-research.md` (`agy agents` lists both).
- Anchored the Neon + Hydrogen pairing in `~/.gemini/GEMINI.md`, `~/.agent-core.md`, and `~/.config/lapis/tools.d/agy.tool.json`, and synced all 5 harnesses via `agent-instructions-sync --sync` (exit 0; parity check passed).

### 2. Phase 1: Authentic Gemini `thought_signature` Capture & Round-Trip Replay
- Added `src/router/thought_signatures.rs`: bounded TTL `ThoughtSignatureCache` (`MAX_ENTRIES = 10_000`, `DEFAULT_TTL = 7200s`, ignores empty/bypass sentinel) and zero-buffering `tap_gemini_sse_stream` SSE stream tap capturing `choices[].delta.tool_calls[].{index, id, extra_content.google.thought_signature}` across split chunks, parallel tool calls, and EOF tail flush.
- Wired `OpenAIToolCall.extra_content` (`src/router/types.rs`), `AppState.thought_signatures`, `src/router/dispatch.rs`, and `src/router/dispatch/provider_overrides.rs` so consecutive Gemini turns replay authentic captured signatures and reserve `skip_thought_signature_validator` strictly for cross-provider hops.
- Added 8 unit tests in `src/router/thought_signatures.rs`, 1 unit test in `provider_overrides.rs`, and 4 end-to-end tests in `tests/test_gemini_thought_signatures.rs`.

### 3. Phase 2: Context-Gated `MiniMax-M4` Routing + MiniMax Reserve Floor
- Added `src/quota.rs`: `QuotaTracker`, `QuotaSnapshot`, `parse_minimax_remains_percent`, and `spawn_quota_pollers` with fail-open staleness semantics (`staleAfterMs`). During live deployment verification, probed `GET https://platform.minimax.io/backend/account/token_plan/remains_percent` directly and patched `src/quota.rs` to parse string-formatted percentages (`"10%"`, `"21%"`) and prefer `model_name == "general"` over `"video"` (plus `current_weekly_status == 2`), with a verbatim live-shape regression test.
- Added `Router.quotaSources` and `Router.tierGates` to `src/config/types.rs`, validation in `src/config/validate.rs`, and context/quota-reserve gating + `bypassOnStrict` / `bypassOnDirect` / optional `promoteToFront` + never-empty safety invariant in `src/router/selection.rs`.
- Wired `spawn_quota_pollers` in `src/main.rs` and updated `scripts/ccr_fallback_policy.py` + `scripts/test_ccr_fallback_policy.py` to govern `minimax,MiniMax-M4` on `config.json` and `config-auth.json` (`maxPromptTokens: 120000`, `minIntervalRemainingPct: 50.0`, `minWeeklyRemainingPct: 20.0`, `bypassOnDirect: true`, `bypassOnStrict: true`, `promoteToFront: false`) while stripping `tierGates`/`quotaSources` from `glm-workers.json` and `ocr-reviewers.json`.
- Added 5 end-to-end tests in `tests/test_tier_gates.rs`.

## Verification Evidence
- `python3 scripts/check_sloc.py` -> exit 0 (`49401/49401`; zero `HOTSPOT_CEILINGS` changes; `router/mod.rs` `1942/1942`, `router/dispatch.rs` `1833/1940`).
- `RUSTC_WRAPPER= cargo fmt --all -- --check` -> exit 0.
- `RUSTC_WRAPPER= cargo clippy --all-features --all-targets --locked -- -D warnings` -> exit 0.
- `RUSTC_WRAPPER= cargo check --no-default-features --locked` -> exit 0.
- `RUSTC_WRAPPER= cargo test --all-features --locked` -> exit 0 (785+ lib tests + all integration suites passed, including `test_gemini_thought_signatures` 4/4 and `test_tier_gates` 5/5; post-quota-fix re-run `quota` 13/13 + `test_gemini_thought_signatures` 4/4 + `test_tier_gates` 5/5 -> exit 0).
- `uv run --no-project python -m unittest discover -s scripts -p 'test_ccr_fallback_*.py'` -> exit 0 (`Ran 55 tests`, OK); `ruff check` & `ruff format --check` -> exit 0.
- Policy deploy & validation: `sync --json` (`changed: ["config.json", "config-auth.json"]`), `check --json` (`changed: []`), and `CCR_ALLOW_UNEXPANDED_CREDENTIALS=true ccr-rust --config ... validate` passed on all 4 consumer configs (backups saved with `.bak-20261204-pre-tier-gates`).
- Idle-gated restarts via `ccr-service-restart <main|worker|auth|ocr> --wait 5m` -> all 4 healthy (`main` pid `55724`, `worker` pid `55909`, `auth` pid `56049`, `ocr` pid `56191`).
- Live `service.stderr.log` confirmed `INFO ccr_rust::quota: Quota snapshot updated source=minimax interval_remaining_pct=Some(90.0) weekly_remaining_pct=Some(79.0)`.
- Live `/v1/responses` 2-turn `ping_tool` round-trips against `strict:gemini-api,gemini-4-hydrogen` on `:3456`:
  - Non-streaming Turn 1 (`call_14404360059659771798`) -> Turn 2 HTTP 200 `completed`.
  - Streaming Turn 1 (`sse_bytes: 1419`, `call_15182471740057813528`) -> Turn 2 HTTP 200 `completed`.

## Non-Claims
- Phase 3 (canonical IR unifying `openai_passthrough_body` vs Anthropic round-trip) was audited (`322208f0`) into an incremental 3A–3D plan but not implemented in this pass.
- Changes in `/Users/kearm/ccr-rust` are uncommitted on `cleanup/20261203` (not committed or pushed).
- Live M4 tier-gating behavior under an actual live Z.AI 429 outage with MiniMax <50% remaining was verified via mock-upstream integration tests (`tests/test_tier_gates.rs`), not by artificially draining the production Z.AI or MiniMax quotas.
