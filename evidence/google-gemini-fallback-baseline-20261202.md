# Google Gemini fallback deployment (2026-12-02)

## Verdict

- **Deployed.** `gemini-api,gemini-4-hydrogen` is live in the shared ccr-rust fallback chain as the second cloud fallback behind MiniMax.
- **Effective chain:** Z.AI `glm-5.4` primary, MiniMax `MiniMax-M3.1-Flash`, Gemini `gemini-4-hydrogen`, Strata `qwen3.8-flash-next-coder`, local27 `qwen3.8-27b-mxfp4`. DeepSeek and Meta are registered but unrouted.
- **Reasoning is dynamic.** No static `force_reasoning_effort` is set; per-request `reasoning_effort` reaches Gemini and changes latency and behavior.
- **Scope decisions:** OpenAI is dropped. `gemini-3.8-flash` is excluded because there is no interest in paying for a 3.8 model. `gemini-4-neon` is excluded for now because existing Neon utilization is high.

## Credentials (fingerprints only, no values)

| Path | Variable | Length | SHA-256 | Prefix | Live result |
|---|---|---:|---|---|---|
| `/Users/kearm/.secrets/gemini-api-key` | `GEMINI_API_KEY` (pasted) | 53 | `bc2463a9ae524b2078624c4a62c6788080b5a7c580aabc3003d8def33b10896c` | `AQ.A` | Works on `generativelanguage.googleapis.com`; registered in `runtime-credentials.json` |
| `/Users/kearm/peeklytic/.env` | `GEMINI_API_KEY` | 53 | `182a6522011642c82989fbf9406efed4c310728132e10ef3403259de7ff3e7d6` | `AQ.A` | Works on `generativelanguage.googleapis.com`; prior working key |
| `/Users/kearm/Archives/projects/bayevolve/.env` | `GOOGLE_API_KEY` | 39 | `9cbf295af9c7af2eea700c983557aa134ea5a0801175ad6603e29049054990bd` | `AIza` | Rejected by the Gemini API: 400 `API_KEY_INVALID` |

The pasted key is stored at `/Users/kearm/.secrets/gemini-api-key` with mode 600 and registered as `GEMINI_API_KEY` in `/Users/kearm/.claude-code-router/runtime-credentials.json` with mode 600. Its value is not printed in this artifact.

## Live chain and consumers

| Tier | Route |
|---|---|
| 1 | `zai,glm-5.4` |
| 2 | `minimax,MiniMax-M3.1-Flash` |
| 3 | `gemini-api,gemini-4-hydrogen` |
| 4 | `strata-b550,qwen3.8-flash-next-coder` |
| 5 | `local27,qwen3.8-27b-mxfp4` |

All four consumers (`config.json`, `config-auth.json`, `glm-workers.json`, `ocr-reviewers.json`) hold this order. The live `config.json` provider entry is:

```json
{
  "name": "gemini-api",
  "api_base_url": "https://generativelanguage.googleapis.com/v1beta/openai",
  "api_key": "${GEMINI_API_KEY}",
  "models": ["gemini-4-hydrogen"],
  "protocol": "openai"
}
```

No transformer and no `force_reasoning_effort` are set. The no-op `anthropic` transformer from the older Gemini documentation is intentionally omitted so OpenAI-compatible passthrough preserves the client body, including `reasoning_effort`.

## Live verification

Explicit router request through `http://127.0.0.1:3456/v1/chat/completions` with model `gemini-api,gemini-4-hydrogen` and `reasoning_effort: low`:

| Field | Result |
|---|---|
| HTTP | 200 |
| Served model | `gemini-4-hydrogen` |
| Usage | 39 prompt / 2 completion / 41 total |
| Text | `OK` |

Dynamic reasoning matrix through the router, same prompt, `max_tokens` 256:

| `reasoning_effort` | HTTP | Latency | Text | Usage |
|---|---:|---:|---|---|
| `low` | 200 | 1,891 ms | `6:30 PM` | 71 prompt / 6 completion / 77 total |
| `medium` | 200 | 2,611 ms | `6:30 PM` | 71 / 6 / 77 |
| `high` | 200 | 3,550 ms | `6:30 PM` | 71 / 6 / 77 |
| `xhigh` | 200 | 2,167 ms | empty | 71 / 0 / 71 |
| omitted | 200 | 3,034 ms | `6:30 PM` | 71 / 6 / 77 |

Latency changes with effort, so the control is reaching the model. The `xhigh` row returned empty text at a 256-token budget because thinking consumed the budget; use a larger `max_tokens` or a lower effort for short outputs. The router's usage object counts input and output tokens but not thought tokens; direct Gemini responses carry `thoughtsTokenCount` separately.

## Reasoning shape

- Native `generationConfig.thinkingConfig.thinkingLevel`: `LOW`, `MEDIUM`, `HIGH` (default), `XHIGH`. `MINIMAL` returns 400 on Hydrogen.
- Native `thinkingBudget` is documented as unsupported on Gemini 4; use `thinkingLevel`.
- OpenAI-compatible `reasoning_effort`: `minimal` maps to `low`, `low` to `low`, `medium` to `medium`, `high` to `high`, `xhigh` to `xhigh`. Omit it for the model default (`high`).
- `reasoning_effort` is per request. ccr-rust leaves it untouched because `force_reasoning_effort` is unset; a static force would overwrite the caller.
- `includeThoughts` returns thought summaries; thoughts are billed. Tool calling returns `thoughtSignature` on `functionCall` parts and must be preserved.

## Metrics surfaces

- `GET /v1/usage` on the live router reports a `gemini-api` tier: 11 requests, 0 failures, 644 input tokens, 41 output tokens, 0 cost, average 2.14 seconds over the probe window.
- `GET /v1/token-audit` records Gemini requests with `message_tokens` but no thought-token field. Direct Gemini `usageMetadata` carries `thoughtsTokenCount`; the router's translated usage does not surface it.
- Gemini API rate limits are per project and per model RPM, TPM, and RPD across Free and Tiers 1 to 3, with spend caps of $10 / $200 / $200 per rolling 10 minutes. Actual per-key remaining values are shown in AI Studio, not exposed by a public quota API.
- Vertex AI remains billing-blocked; `aiplatform.googleapis.com` and `monitoring.googleapis.com` are enabled on `project-77cc1c4b-e7f7-44f5-b72`, but API keys are rejected and billing is disabled.

## Deployment record

| Step | Command | Exit | Result |
|---|---|---:|---|
| Unit tests | `uv run --no-project python -m unittest discover -s scripts -p 'test_ccr_fallback_*.py'` | 0 | 51 tests OK |
| Lint | `uv run --no-project ruff check scripts/ccr_fallback_policy.py scripts/test_ccr_fallback_policy.py` | 0 | All checks passed |
| Policy check | `ccr-fallback-policy check --json` | 1 before sync | Four consumers changed |
| Preflight | `ccr-fallback-policy preflight --json` | 0 | `ok: true`; `gemini-api` ok 200; DeepSeek and Meta in `registered_not_routed` |
| Sync | `ccr-fallback-policy sync --json` | 0 | Four consumers changed; restart required |
| Policy recheck | `ccr-fallback-policy check --json` | 0 | `changed: []` |
| Restart main | `ccr-service-restart main --wait 5m` | 0 | PID 96529 -> 51453, health true |
| Restart worker | `ccr-service-restart worker --wait 5m` | 0 | PID 20026 -> 52040, health true |
| Restart auth | `ccr-service-restart auth --wait 5m` | 0 | PID 12856 -> 52194, health true |
| Restart ocr | `ccr-service-restart ocr --wait 5m` | 0 | PID 28709 -> 52344, health true |
| Router probe | explicit `gemini-api,gemini-4-hydrogen` request | 200 | Served `gemini-4-hydrogen`, text `OK` |

Changed paths: `scripts/ccr_fallback_policy.py`, `scripts/test_ccr_fallback_policy.py`, `docs/shared-fallback-policy.md`, `docs/gemini-integration.md`, `CHANGELOG.md`, live `~/.claude-code-router/fallback-policy.json`, `~/.claude-code-router/runtime-credentials.json`, and the deployed module `~/.local/share/ccr-routing/ccr_fallback_policy.py`.

## Non-claims

- The repository quality gate fails on pre-existing unrelated dirty work: Python format/lint/type errors in `ccr_anomaly.py`, `ccr_crash_watch.py`, and their tests; Rust SLOC ratchet overages in `router/streaming.rs` and `sse.rs`; and an AGENTS.md judgment-tier paragraph test. None reference the files changed here.
- DeepSeek and Meta remain registered but unrouted; preflight reports `ok: true` and lists them in `registered_not_routed`.
- `xhigh` returned empty text at a 256-token budget; this is a token-budget interaction, not a provider outage.
- Router usage metrics do not include thought tokens; direct Gemini responses do.
- Neon remains in the raw catalog and prior probe artifacts but is excluded from the deployed plan.
- No OpenAI or 3.8 Flash route was added.
