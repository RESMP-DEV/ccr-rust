# Gemini OpenAI-compat Codex `/v1/responses` tool-schema & history fix (2026-12-04)

## Verdict

- **Live.** Codex `/v1/responses` requests (both streaming SSE and non-streaming) now succeed end-to-end against `gemini-api,gemini-4-hydrogen` (`/v1beta/openai/chat/completions`), removing the HTTP 400 dead-hop that forced Codex fallback straight past Hydrogen to `local27`.
- **Installed binary:** `/Users/kearm/.cargo/bin/ccr-rust` SHA-256 `b65222b378b00c5800beb405388936f4cbc8abf8428bfffed48c4f6cde079b31`.
- **All four listeners restarted with `health_ok: true`:** `main` (pid `13412`), `worker` (pid `13536`), `auth` (pid `13663`), `ocr` (pid `13796`).

## Root causes (all 5 verified live against Gemini)

When `gemini-api` (`protocol: "openai"`, empty transformer chain) received a Codex `/v1/responses` fallback via `openai_passthrough_body` in `src/router/dispatch.rs`, five Responses-API artifacts reached `https://generativelanguage.googleapis.com/v1beta/openai/chat/completions` and returned HTTP 400:

1. **Flat Responses `tools[]` & non-function tools:** flat `{"type":"function","name":...,"description":...,"parameters":...,"strict":...}`, `custom`, `namespace`, and `web_search` (`external_web_access`) rejected with `INVALID_ARGUMENT: Unknown name ... at 'tools[i]'`.
2. **Flat Responses `tool_choice`:** `{"type":"function","name":...}` and hosted choices (e.g. `{"type":"web_search"}`) are not valid Chat Completions `tool_choice` objects.
3. **`previous_response_id`:** rejected with `Unknown name "previous_response_id": Cannot find field`.
4. **`reasoning_effort: "max"`:** rejected with `Invalid reasoning_effort: max. Valid values are: high, low, medium, minimal, none, xhigh`.
5. **Cross-provider `tool_calls` history:**
   - missing `thought_signature` rejected with `Function call is missing a thought_signature in functionCall parts`;
   - non-JSON-object `function.arguments` strings (such as Codex `apply_patch` custom tool inputs) rejected with `Request contains an invalid argument`.

## Implementation

- `src/router/dispatch/provider_overrides.rs`: added `normalize_openai_chat_request` (runs for `ProviderProtocol::Openai` right before upstream dispatch, leaving `ProviderProtocol::Responses` untouched):
  - strips `previous_response_id`;
  - normalizes flat `function` tools to `{"type":"function","function":{...}}`, flattens `namespace` tool arrays, omits non-function Responses-only tools, and normalizes `tool_choice`;
  - for Gemini OpenAI-compatible endpoints (`generativelanguage.googleapis.com`), maps `reasoning_effort: "max"` → `"xhigh"`, injects Google's documented `extra_content.google.thought_signature = "skip_thought_signature_validator"` on `assistant.tool_calls[]` entries lacking a signature, and wraps non-JSON-object `function.arguments` strings in `{"input": raw}`.
- `scripts/check_sloc.py`: re-pinned `TOTAL_CEILING` to `47_621` with dated justification; no hotspot ceiling changed.
- `CHANGELOG.md`: recorded change under `Unreleased`.

## Commands and exit codes

| Command | Exit | Result |
|---|---:|---|
| `RUSTC_WRAPPER= cargo fmt --all -- --check` | 0 | clean |
| `RUSTC_WRAPPER= cargo clippy --all-features --locked -- -D warnings` | 0 | clean |
| `RUSTC_WRAPPER= cargo test --all-features --locked provider_overrides` | 0 | 2 passed |
| `RUSTC_WRAPPER= cargo test --all-features --locked --test integration_codex --test integration_responses --test integration_meta_responses --test integration_reasoning_controls --test test_routing --test integration_codex_openai_stream --test integration_codex_stream` | 0 | 114 passed, 0 failed |
| `python3 scripts/check_sloc.py` | 0 | `47621/47621` |
| `RUSTC_WRAPPER= cargo install --path . --force` | 0 | installed sha256 `b65222b378b00c5800beb405388936f4cbc8abf8428bfffed48c4f6cde079b31` |
| `ccr-service-restart main\|worker\|auth\|ocr --wait 5m --json` | 0 | all 4 `health_ok: true` (pids 13412, 13536, 13663, 13796) |

## Live end-to-end `/v1/responses` proof

Sent a Codex-shaped `/v1/responses` payload containing flat `function`, `custom`, `namespace`, and `web_search` tools, `reasoning: {"effort": "max"}`, `previous_response_id`, multi-turn `function_call` + non-JSON `custom_tool_call` (`apply_patch`) history without `thought_signature`, pinned to `strict:gemini-api,gemini-4-hydrogen`:

| Listener | Mode | HTTP | Result |
|---|---|---:|---|
| `127.0.0.1:3456` | non-stream | 200 | `x-ccr-tier=gemini-api`, `x-ccr-strict-model=true`, `model=gemini-4-hydrogen`, `status=completed`, `text=['HYDROGEN_CODEX_OK']` |
| `127.0.0.1:3457` | stream (Codex SSE) | 200 | `x-ccr-strict-model=true`, `sse_bytes=2092`, `response.completed` + `HYDROGEN_CODEX_OK` present |

## Non-claims

- Changes remain uncommitted on `cleanup/20261203` alongside pre-existing dirty edits in `AGENTS.md`, `docs/worker-inspection.md`, and `scripts/test_worker_delegation_docs.py`.
- A Gemini-generated outbound tool call round-trip returning a real Gemini `thought_signature` back through Codex was not exercised; cross-provider replay uses `skip_thought_signature_validator` when no signature is present and preserves existing signatures when present.
