# 2026-12-04 CCR Phase 3 Canonical Encoders + MiniMax Utilization & GLM-5.3 Spike Audits

- **Date:** 2026-12-04 (PST) / 2026-12-05T01:48Z
- **Orchestrator:** Gemini 4 Neon (High) in Antigravity (`agy` 1.5.18)
- **Sub-agents (Gemini 4 Hydrogen, `Model: "flash"` -> `gemini-4-hydrogen-tiered-high`):**
  - Phase 3 deep audits: `1e27af09` (Transformers & Anthropic), `c666cd68` (OpenAI & Responses), `cc50f90e` (Router coupling & SLOC)
  - Phase 3 disjoint implementation: `072d3520` (`gp_router`, `stickiness`, `frontend/codex`), `63aa17ca` (`src/router/encoders/*`, `responses_protocol.rs`), `393eea07` (`openai_compat.rs`, `translate_request.rs`)
  - Quota & spike audits: `2528d0e7` (MiniMax live cap verification), `9d084045` (CCR traffic, context CDF, M4 break-off points), `c4c909a2` (GLM-5.3 non-flash spike hunt)
- **Repository:** `/Users/kearm/ccr-rust` (branch `cleanup/20261203`; pre-existing dirty files `AGENTS.md`, `docs/worker-inspection.md`, `scripts/test_worker_delegation_docs.py` preserved untouched)
- **Installed binary:** `/Users/kearm/.cargo/bin/ccr-rust` (SHA-256 `c7d7f8e14a0fb021ce12368c446fb7b1a28774d542ba4e7e14f61043f50de387`)

## 1. Phase 3 Shipped: Explicit Per-Protocol Upstream Encoders & Cleanup
- Replaced the conditional `openai_passthrough_body` fast-path vs Anthropic round-trip split (`src/router/dispatch.rs:471`), `request_for_tier`, and magic JSON sentinel injection (`__ccr_responses_request`) with typed `InboundPassthrough` (`src/router/types.rs`) and explicit per-protocol encoders in `src/router/encoders/{mod,anthropic,openai,responses,tests}.rs`.
- Fixed real field-loss defects uncovered during audit:
  - `src/frontend/codex.rs`: stopped dropping `top_p`, `n`, `presence_penalty`, `frequency_penalty`, `logit_bias`, `user`, `response_format`, `seed`, and string `stop`.
  - `src/router/types.rs` + `encoders/anthropic.rs`: added `#[serde(flatten)] pub extra` to `AnthropicRequest` and stopped re-deserializing transformer output through a closed struct, preserving `tool_choice`, `stop_sequences`, `top_p`, `top_k`, `metadata`, `service_tier`, and transformer-added keys while still stripping forbidden OpenAI/internal keys (`reasoning_effort`, `reasoning`, `__ccr_responses_*`).
  - `src/router/encoders/openai.rs`: unified `chain.is_empty()` and `!chain.is_empty()` by merging transformer deltas (`max_tokens`, `tools`, `messages`, added keys, intentional removals) onto preserved OpenAI Chat payloads without losing `tool_choice`, `stop`, `top_p`, `response_format`, raw `apply_patch` `arguments`, `extra_content`, or tool `strict`, and honored `forced_non_streaming` on passthrough.
  - `src/router/translate_request.rs`: skipped `redacted_thinking` blocks on OpenAI translation instead of stringifying raw JSON into text.
  - Widened `temperature` from `Option<f32>` to `Option<f64>` (`config/mod.rs`, `frontend/mod.rs`, `router/types.rs`, `frontend/{claude_code,codex}.rs`) to eliminate `f32` precision drift (`0.2 -> 0.20000000298023224`) when serializing through `serde_json::Value`.
  - Decoupled `src/gp_router.rs` and `src/stickiness.rs` from `crate::router::AnthropicRequest`.
  - Updated `src/router/selection.rs` so `promoteToFront` applies to friendly aliases resolved to `config.router().default` (`ccr-primary`, `glm-5.4`) while still honoring explicit `provider,model` direct pins and `strict:*`.
- **Hotspot SLOC reductions (ratchet tightened in `scripts/check_sloc.py`):**
  - `router/mod.rs`: `1,942 -> 1,869` (`-73` lines)
  - `router/dispatch.rs`: `1,833 -> 1,648` (`-185` lines; ceiling lowered `1,940 -> 1,648`)
  - Total `src/**/*.rs`: `51,074/51,074` (includes `911` lines of encoder unit tests in `src/router/encoders/tests.rs`).

## 2. Phase 3 Verification Evidence
- `python3 scripts/check_sloc.py` -> exit 0 (`51074/51074`).
- `RUSTC_WRAPPER= cargo fmt --all -- --check` -> exit 0.
- `RUSTC_WRAPPER= cargo clippy --all-features --all-targets --locked -- -D warnings` -> exit 0.
- `RUSTC_WRAPPER= cargo check --no-default-features --locked` -> exit 0.
- `RUSTC_WRAPPER= cargo test --all-features --locked` -> exit 0 (`801` lib tests + all integration suites incl. `integration_preset_cli`, `integration_meta_responses`, `integration_codex`, `integration_responses`, `integration_reasoning_controls`, `test_gemini_thought_signatures`, `test_tier_gates`, `test_routing` 54/54); post-selection-fix `router::selection` 6/6 -> exit 0.
- Idle-gated restarts via `ccr-service-restart <main|worker|auth|ocr> --wait 5m` -> all 4 healthy (`main` pid `14112`, `worker` pid `14266`, `auth` pid `14410`, `ocr` pid `14539`).
- Live probes on all 3 encoders:
  - `/v1/responses` -> `strict:gemini-api,gemini-4-hydrogen` (`:3456`): HTTP 200 `gemini-api` `completed`.
  - `/v1/chat/completions` -> `strict:zai,glm-5.4` (`:3456`): HTTP 200 `zai` `glm-5.4`.
  - `/v1/messages` -> `strict:minimax,MiniMax-M3.1-Flash` (`:3457`, with `top_p: 0.9`): HTTP 200 `minimax` `MiniMax-M3.1-Flash`.

## 3. Empirical MiniMax Utilization & Break-Off Points (`2528d0e7`, `9d084045`)
- Live `remains_percent` (`2026-12-05T01:27:36Z`): `general` 5h **`17%` used** (resets `2026-12-05T05:00Z` / `21:00 PST`), weekly **`22%` used** (resets `2026-12-07T00:00Z` / `Dec 6 16:00 PST`, `46h 32m` remaining); `video` `0/3` daily, `0/21` weekly.
- Threshold-to-threshold M3.1-Flash slope (`11% -> 17%`, `$0.6530 / 0.06`) = **`$10.88/5h` (`$108.83/wk`)**, matching morning `$10.90/5h` calibration within `0.2%` (no MiniMax adjustment on legacy Token Plan; M Plan's no-5h-cap M4 perk applies to M Plan only per `platform.minimax.io/docs/m-plan/token-plan-notice`).
- Qoder `dfmodel` served `0` of `948` worker runs in 7d (100% of served worker runs used CCR `:3457`). Workers only switched to `MiniMax-M3.1-Flash` primary `14.5h` ago and burn only `~6.9%` of 5h (`23.3%` of weekly bar = `$25.42/wk` Flash).
- To reach `60–80%` weekly utilization while preserving the `50%` 5h reserve floor for workers, `main` M4 with `promoteToFront: true` breaks off at **`maxPromptTokens: 75,000–80,000`** under the 7d CDF (`n=16,700`, `14.9% <= 80K` -> `82.8%` combined weekly, `25.9%` 5h M4) or **`100,000–120,000`** under the recent Dec 3–5 deeper-context CDF (`n=3,380`, `14.9% <= 120K` -> `71.1%` combined weekly, `17.2%–25.8%` 5h M4).

## 4. GLM-5.3 Non-Flash Spike Attribution (`c4c909a2`)
- M4 CCR sent **0** non-flash `glm-5.3` requests across all 4 listeners (`9,361` logged entries over 48h), and every config/snapshot retains `modelMap: {"glm-5.3": "glm-5.4", "glm-5.3-flashx": "glm-5.4"}`.
- Z.AI `credit-usage/usage-detail` recorded **`194,429,112`** non-flash `glm-5.3` tokens on `2026-12-04 CST` (`98.53%` cached input) plus `60` Z.AI native MCP tool calls (`40` `search-prime`, `20` `web-reader`) and `~68–74 calls/hr` `glm-5.3-flash` during hours when M4 CCR logged `0` calls.
- Only 3 of 10 Z.AI API keys show `lastUseTime == "2026-12-05"` (CST): `"OC"` (M4 CCR), `"zcode-api-key"` (M4 ZCode/modelctl polling), and **`"Eden"` (`[revoked key id redacted]`, created `2026-10-30`, absent from M4)**.

## Non-Claims
- `/Users/kearm/ccr-rust` changes remain uncommitted on `cleanup/20261203`.
- `promoteToFront` was NOT flipped to `true` in live `fallback-policy.json` yet (left at `false` pending user confirmation of cutoff and policy change).
- M4's `$3.20/5h` cap was not re-measured on `2026-12-05 UTC` (`0` M4 calls occurred in the current 5h window).
- Z.AI's monitor endpoints do not expose per-key usage breakdown, so local telemetry cannot prove 100% of the off-CCR `glm-5.3` traffic came from `"Eden"` vs an externally copied `"OC"` / `"zcode-api-key"`.

## 2026-12-05 Addendum
- `promoteToFront` is now `true` and `maxPromptTokens` is `100000` in the live policy; the current integrity pin is `e620d19b0f4d8a5dfd84a1b82da80cbbc8fbd733cb7db016d6f657ce53b2f1f0`.
- Live verification on :3456 and :3461 served `MiniMax-M4` for `glm-5.4` alias requests, superseding the "NOT flipped" non-claim above.
- The `"Eden"` key id prefix was redacted from this receipt; the key itself was revoked on 2026-12-05.
