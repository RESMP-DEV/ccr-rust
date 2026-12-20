# JSON contract audit

`ccr-json-contract-audit` answers two questions that recur whenever a client
asks CCR for JSON:

1. Does this route actually enforce `response_format: json_schema`, or does it
   only forward the prompt?
2. Does this client rely on prompt-written JSON without a validation or retry
   path?

The anti-pattern is the gap between those answers. A prompt-only client on a
schema-capable route is leaving free enforcement on the table. A client that
requests `response_format` on a translating route is silently losing it. A
requested `provider,model` can also be served by a fallback tier, so the model
that answers, and therefore the enforcement behavior, can differ from the pin.

## The probe

`probe` sends a contradictory request. The schema requires two nonce keys
(`k_<hex>` and `n_<hex>`) with `additionalProperties: false`, while the prompt
asks for `name` and `count`:

```json
{"response_format":{"type":"json_schema","json_schema":{"name":"ccr_contract_probe","strict":true,"schema":{"type":"object","properties":{"k_1a2b3c4d":{"type":"string"},"n_1a2b3c4d":{"type":"integer"}},"required":["k_1a2b3c4d","n_1a2b3c4d"],"additionalProperties":false}}}
```

A reply carrying the nonce keys proves enforcement. A reply carrying `name` or
`count` proves the model merely followed the prompt. An unparseable reply or a
non-200 status is recorded as `invalid_json` or `error`, never as enforcement.

A second request uses `response_format: json_object` with a prompt that asks
for the plain word `hello` and says "Do not return JSON". A parsed reply shows
the weaker `json_object` mode returned valid JSON; it still guarantees only
valid JSON, not an object, the required keys, or the types.

Each probe records the requested model, the served model, `fallback`, status,
latency, content, parsed JSON, usage, and finish reason. Fallback is reported
whenever the served model differs from the pin after stripping the provider
prefix.

### Live evidence, 2026-12-20

Against `http://127.0.0.1:3458/v1` on this machine:

| Requested route | Probe | Served model | Outcome |
| --- | --- | --- | --- |
| `zai,glm-5.4` | `json_schema` | `glm-5.4` | `enforced` |
| `minimax,MiniMax-M3.1-Flash` | `json_schema` | `glm-5.4` | `enforced` (fallback) |
| `zai,glm-5.4` | `json_object` | `glm-5.4` | `json_object_valid` |

The schema keys `alpha` and `beta` overrode a prompt asking for `name` and
`count` in the first live run, which is the proof that this was enforcement,
not prompt compliance. The MiniMax pin was served by `glm-5.4`, so a client
that assumed MiniMax answered would have been wrong about the model even
though the schema held.

CCR forwards `response_format` on native OpenAI passthrough routes. The
Anthropic Messages translation omits it, as documented in
[Configuration](configuration.md#reasoning-controls-across-protocols), so
prompt-only with validation remains the correct contract on that path. The
claim that CCR cannot enforce a schema is route-specific, not universal.

## The scan

`scan` walks code files and records the first matching lines for each marker:

| Marker | What it finds |
| --- | --- |
| `prompt_contracts` | Prompt text that asks for JSON output |
| `call_sites` | LLM HTTP endpoints or SDK entry points |
| `json_schema_requests` | `json_schema` requests |
| `json_object_requests` | `json_object` requests |
| `tool_contracts` | Tool or function-calling contracts |
| `parsers` | JSON parsing of a reply |
| `validators` | Retry, validation, or exception handling |

Prompt evidence must sit in prompt-shaped context: a quoted string or a
prompt-building keyword, not a comment, an error message, a CLI
`--output-format json` flag, or a `completion.json` field access. A cross-line
instruction counts only inside a multi-line literal, whether triple-quoted, a
backtick template, or backslash-continued, so a mispaired quote in shell or a
Rust lifetime cannot turn code into prompt evidence. A same-line match counts
when it is fully inside one string or when it concatenates string literals on
the same line. `conversation_validated` counts as an LLM call site, so its
validator is not discarded. A validator
counts only in a file that also makes an LLM call, so deploy helpers and
build scripts do not masquerade as validation paths. Validation is scoped per
file: a validator in one client does not cover an unvalidated client in
another file. Test directories and test filenames are skipped by default.

The contract is the strongest mechanism present: `response_format_json_schema`,
`response_format_json_object`, `native_tool_schema`, `prompt_only`, `mixed`,
or `none`. `mixed` means a schema request and prompt-written JSON both exist
and deserves a read. `prompt_only_unvalidated` means prompt-written JSON with
no retry or validation marker, which is the anti-pattern.

The scan is a locator, not a verifier. It is heuristic and language-agnostic;
it skips build outputs and test files by default (`--include-tests` includes
tests). Use `probe` for the route truth and the scan to find the clients that
need it.

## Audit

`audit` probes the route and scans the repository, then reports:

| Verdict | Severity | Meaning |
| --- | --- | --- |
| `schema-requested-but-route-drops` | high | A `json_schema` request is silently lost on the probed route |
| `probe-inconclusive` | medium | The probe errored or returned invalid JSON; enforcement is unknown, not disproven, and `--fail-on high` still blocks on it |
| `prompt-only-unvalidated` | high if enforced, else medium | Prompt JSON with no validation or retry |
| `served-model-fallback` | medium | The served model differs from the pin |
| `json-object-only` | low | Only `json_object`, so keys and types still need validation |
| `prompt-only-on-schema-capable-route` | info | Prompt JSON with validation, while the route could enforce a schema; a deliberate tradeoff |
| `prompt-only-unverified-route` | medium | Prompt JSON with validation, but the route probe was inconclusive |
| `prompt-only-justified` | info | Prompt JSON with validation on a route that does not enforce |
| `schema-requested-and-enforced` | info | The route enforces the requested schema |
| `served-model-unknown` | low | A response carried no model label |
| `clean` | info | No contract markers |

## Usage

```bash
# Install the wrapper (or invoke scripts/ccr_json_contract_audit.py directly)
install -m 755 scripts/ccr-json-contract-audit ~/.local/bin/ccr-json-contract-audit

ccr-json-contract-audit probe \
  --base-url http://127.0.0.1:3458/v1 \
  --model 'zai,glm-5.4' \
  --model 'minimax,MiniMax-M3.1-Flash' \
  --json --fail-on not-enforced

ccr-json-contract-audit scan --root /Users/kearm/openrabbit --json

ccr-json-contract-audit audit \
  --root /Users/kearm/openrabbit \
  --base-url http://127.0.0.1:3458/v1 \
  --model 'zai,glm-5.4' \
  --fail-on high --json

ccr-json-contract-audit selftest
```

`probe` exits 1 for `--fail-on not-enforced`, `fallback`, or `any`. `scan`
exits 1 for `--fail-on anti-pattern` or `any`. `audit` exits 1 for
`--fail-on high` (including an inconclusive probe, because a failed measurement
is not a clean result) or `any`. The default is `none`, so a report is never a
failure unless the caller asks for one.

## Non-claims

The probe proves behavior on the tested route at the tested time. A provider
change, a different fallback tier, or an Anthropic Messages translation can
change it. The probe does not prove that a schema is semantically correct, only
that the route enforced the requested keys and types. The scan is heuristic and
does not prove that a prompt is the one sent to the model; read the cited lines.
