# MiniMax setup and operations

Use this page when adding MiniMax to an ordinary CCR configuration, running
several MiniMax credentials, or operating the main workstation's shared
fallback chain. The two hard requirements are easy to miss:

1. Use the official model ID `MiniMax-M4`. The governed shared policy routes
   and advertises only `MiniMax-M4`; `MiniMax-M3.1-Flash` was removed from
   every route and from the provider's model list on 2026-12-04.
2. Configure `transformer: {use: ["minimax"]}` explicitly. CCR does not select
   a transformer from the provider name.

Skipping either requirement can still return HTTP 200 while serving the wrong
model or omitting all MiniMax compatibility handling.

## Choose the setup path

| Situation | Correct path |
| --- | --- |
| One ordinary CCR config | Add the provider fragment below, add its exact route, validate, start or restart that router, and run a representative tool round trip. |
| Multiple MiniMax credentials or a custom provider name | Use separate provider names and credential variables. Keep the MiniMax API host and explicit transformer. Names containing `minimax`, or a MiniMax API host, receive the dispatch-level M3-family guard. |
| Main workstation shared fallback | Change `scripts/ccr_fallback_policy.py` in a reviewed source change. Deploy the source module to the service root, align the derived policy, run policy tests and preflight, sync consumers, and restart only idle listeners. See [Shared fallback policy](shared-fallback-policy.md). |
| Existing route behaves oddly | Check the exact model ID, transformer entry, running process image, live route counters, and a real tool call. A model catalog or health response alone is not acceptance. |

## Provider fragment

For a standalone configuration, start with this provider fragment:

```json
{
  "name": "minimax",
  "api_base_url": "https://api.minimax.io/anthropic/v1",
  "api_key": "${MINIMAX_API_KEY}",
  "protocol": "anthropic",
  "auth_header": "authorization",
  "models": ["MiniMax-M4"],
  "modelMap": {"MiniMax-M3.1-Flash": "MiniMax-M4"},
  "transformer": {"use": ["minimax"]}
}
```

Add a matching route to `Router.default` or `Router.tiers`:

```json
"minimax,MiniMax-M4"
```

The `modelMap` entry is what keeps a stale `minimax,MiniMax-M3.1-Flash` pin off
the retired model: dispatch matches the provider name rather than model
membership, so `Provider.models` alone does not stop an explicit pin.

The router process must have `MINIMAX_API_KEY` in its environment. CCR does
not load a `.env` file itself. Keep credential values out of the config and
out of shell history.

For a second credential, use a distinct name and variable, for example
`minimax-personal` with `${MINIMAX_PERSONAL_API_KEY}`. Keep the same API host
and transformer entry. Separate CCR configs, ports, logs, and persistence
namespaces are preferable when the plans must not share quota or fallback.

## Model IDs and provider names

`MiniMax-M3.1-Flash` is the official launched ID. A live 2026-10-19 model
listing contains it (and not a preview entry), and direct requests to both the
official ID and a legacy preview pin return HTTP 200 with the response `model`
matching each request. CCR therefore resolves M3-family requests through the
dispatch guard described below instead of passing an ambiguous alias upstream.

CCR recognizes the M3 family as:

- exact `MiniMax-M3` or `minimax-m3`, case-insensitively;
- any model beginning with `MiniMax-M3.`;
- the legacy preview ID.

For a MiniMax provider, dispatch resolves an M3-family request through a guard
before the transformer chain is built: it sends `MiniMax-M3.1-Flash` only when
the provider lists that exact id in `models`; otherwise it sends the provider's
first configured model, and it keeps the requested name when the provider
configures no models at all. A provider-level `modelMap` resolves first and
wins over the guard. The transformer injects only Anthropic-style
`thinking: {type: "adaptive"}` and does not add the OpenAI-only
`reasoning_split: true`.

Provider detection is not limited to a provider literally named `minimax`. A
provider name containing `minimax`, such as the shipped
`minimax-anthropic` example, or a MiniMax API host receives the same M3-family
handling. Dispatch canonicalization and pricing resolution share one predicate,
so a differently named MiniMax provider does not lose canonical pricing.
Model-keyed transformer overrides still resolve by the requested route name;
do not rely on that as a reason to keep an ambiguous model alias.

On the main workstation's governed policy the M3.1 ID is no longer routed or
advertised: the `minimax` provider lists only `MiniMax-M4`, and its
provider-level `modelMap` rewrites an explicit `MiniMax-M3.1-Flash` request
onto `MiniMax-M4` at dispatch time. That map key is the exact
`MiniMax-M3.1-Flash` id, so the other M3-family names are held by the dispatch
guard instead: the governed provider does not list `MiniMax-M3.1-Flash` in
`models`, so an M3-family pin resolves to the provider's first configured
model, `MiniMax-M4`. That guard closes the alias hole where `MiniMax-M3`,
`minimax-m3`, `MiniMax-M3.1`, and `MiniMax-M3.1-Flash-Preview` were still
served `MiniMax-M3.1-Flash`.

M2.x models are a different compatibility family. They keep the
`reasoning_split` handling and are not canonicalized to M3.1.
Check MiniMax's current model reference before assigning capabilities or
context limits across generations.

## MiniMax M4

`MiniMax-M4` is the official M4 model ID. It uses the same Anthropic-compatible
provider shape as M3.1: `api_base_url` `https://api.minimax.io/anthropic/v1`,
`protocol: "anthropic"`, `auth_header: "authorization"`, and the explicit
`minimax` transformer. Since 2026-12-04 the governed shared provider lists both
`MiniMax-M4` (seated on `config.json` and `config-auth.json` strictly behind
both Z.AI tiers `zai,glm-5.4` and `zai,glm-5.3-flash` so primary sessions use
it only when Z.AI is out, and kept direct-only on `glm-workers.json` so
parallel worker bursts cannot drain the legacy Token Plan M4 window) and
`MiniMax-M3.1-Flash` (the scoped-worker primary and shared flat-rate tier ahead
of `zai,glm-5.4`, with ~15-17x more tokens per MiniMax quota unit than M4).

M4 requires adaptive thinking, and it cannot be disabled: the transformer
injects `thinking: {type: "adaptive"}` on every M4 request. A disabled-thinking
configuration is not supported for this model.

M4 has a 1M context window. Its maximum output is 262144 tokens, with 131072
recommended.

Only the M3 family is subject to the dispatch guard. A request for
`MiniMax-M4` is sent upstream as `MiniMax-M4`; CCR does not rewrite it onto
the M3.1 ID. A provider-level `modelMap` wins over the guard, which is how the
governed `minimax` provider sends an explicit `MiniMax-M3.1-Flash` request as
`MiniMax-M4`, while the guard resolves every other M3-family name to that
provider's first configured model.

## Required transformer

The MiniMax transformer is required for:

- adaptive thinking injection;
- M3.1 `thinking.type: "enabled"` normalization to the hosted API's
  `adaptive` spelling;
- canonicalization on paths that invoke the transformer directly;
- malformed assistant-history cleanup;
- complete-response cleanup;
- streaming transport-corruption cleanup.

The registry does not infer a transformer from `provider.name`. A provider
without the explicit transformer entry builds an empty chain. This was a real
production defect: the MiniMax transformer existed in the registry but none of
its behavior ran until the shared policy pinned its `use` entry.

## Interleaved-thinking replay

MiniMax M3.1 Flash officially requires the complete ordered assistant response,
including signed `thinking` blocks, to be replayed with tool results. CCR
preserves that contract across its Codex/OpenAI Responses frontend:

1. an Anthropic `thinking` block and its opaque `signature` remain structured
   and hidden;
2. non-streaming and streaming converters expose a Responses `reasoning` item
   whose `encrypted_content` carries the ordered provider blocks;
3. on the next Responses request, adjacent `reasoning`, assistant message, and
   function-call items are regrouped into one Anthropic assistant turn;
4. the matching `tool_result` follows immediately in the next user turn.

The transformer never rewrites hidden MiniMax thinking into visible text. A
valid MiniMax response may contain a tool call without thinking; CCR does not
synthesize a block in that case. `metadata` is passed through because MiniMax
supports it, while explicit `thinking.type: "disabled"` is left for the
provider's documented HTTP 400 validation.

## Malformed-output behavior

Observed MiniMax transport corruption includes quote-only assistant text, a
provider delimiter, an embedded NUL, and tool tags carrying MiniMax's zero-width
transport marker. The transformer removes such text from assistant history
while preserving `tool_use` blocks and their adjacent tool-result pairing. User
messages are never rewritten.

If malformed text is removed and neither visible text nor a usable `tool_use`
block remains, CCR inserts `[MALFORMED_MINIMAX_OUTPUT_REMOVED]` to keep the
turn structurally valid. Complete responses use the same text rules. Streaming
deltas are fragments, so ordinary whitespace and quotation marks are preserved;
only a confirmed transport marker is cleared.

This is transport hygiene, not a claim that MiniMax output quality is uniformly
good. A clean mocked test or short live window does not prove all future
responses are clean.

## Standalone validation

After configuring the provider and route:

```bash
ccr-rust --config /path/to/config.json validate
```

Start or restart the intended router, then check its loopback health endpoint.
Use the actual port from that config:

```bash
curl --fail --silent http://127.0.0.1:3456/health
curl --fail --silent http://127.0.0.1:3456/v1/models
```

`/health` proves the listener is alive. `/v1/models` proves the configured
catalog is exposed, not that the account can complete a request. Finish with a
representative client tool round trip as described in
[Local operation](local-operation.md#prove-the-selected-path). For MiniMax,
also confirm that a non-streaming response echoes the served model:
`MiniMax-M4` for an M4 route, `MiniMax-M4` for an explicit
`minimax,MiniMax-M3.1-Flash` pin on a provider that carries the `modelMap`
entry above, `MiniMax-M4` for any other M3-family alias or the legacy preview
ID on that same provider because the dispatch guard resolves it to the first
configured model, and `MiniMax-M3.1-Flash` only on a provider that still lists
that id in `models`.

## Governed fallback runbook

This section applies to the main workstation policy consumed by
`~/.claude-code-router/serve*.py`. The source authority is
`scripts/ccr_fallback_policy.py`; the JSON policy and generated consumer
configs are derived state.

1. Make and review the source change. Route or shared-provider expansion is
   not an edit to `fallback-policy.json`.
2. Run the policy tests:

   ```bash
   uv run --no-project python -m unittest discover -s scripts \
     -p 'test_ccr_fallback_*.py'
   ```

3. Build and install the reviewed router binary if the change includes Rust.
4. Deploy the reviewed policy module to the service root. Launchers import
   their installed copy, not the Git worktree. Back up the previous installed
   copy first:

   ```bash
   cp scripts/ccr_fallback_policy.py \
     ~/.claude-code-router/ccr_fallback_policy.py
   ```

   Clear the service root's stale `__pycache__` entries for that module. A
   stale installed copy makes startup fail with a shared-provider mismatch.
5. If `MACHINE_SHARED_PROVIDERS` changed, align the corresponding provider
   definitions in `~/.claude-code-router/fallback-policy.json` with the
   reviewed source. `sync` validates this equality before rewriting consumers;
   it is not a route-expansion bypass.
6. Run preflight and resolve every failed provider before changing a route:

   ```bash
   uv run --no-project python scripts/ccr_fallback_policy.py \
     --root ~/.claude-code-router preflight --json
   ```

7. Run `check`, then `sync`:

   ```bash
   uv run --no-project python scripts/ccr_fallback_policy.py \
     --root ~/.claude-code-router check --json
   uv run --no-project python scripts/ccr_fallback_policy.py \
     --root ~/.claude-code-router sync --json
   ```

8. Restart each affected listener only when its `ccr_active_requests` gauge is
   zero. Do not interrupt active reviewer, worker, or client streams.
9. Re-run health, catalog, exact-model, and representative tool-call checks on
   every restarted listener.

A failing provider in preflight blocks a route change. It does not by itself
block a binary-only swap that leaves the route set unchanged, but the failure
must still be recorded and resolved separately. For example, DeepSeek HTTP 402
is an account-funding condition, not a MiniMax routing result.

## Failure triage

| Symptom | First checks |
| --- | --- |
| HTTP 200 but the served model is `MiniMax-M3` | Request the exact preview ID; inspect a non-streaming model echo rather than trusting status. |
| HTTP 200 but the served model is `MiniMax-M3.1-Flash` on the governed chain | The removed model must not be served: confirm the `minimax` provider `modelMap` entry, that `models` does not list the M3.1 ID so the dispatch guard resolves M3-family pins to the first configured model, and that the listener restarted after the change. |
| No adaptive thinking or malformed-output cleanup | Confirm `transformer: {use: ["minimax"]}` in the active config and that the listener restarted after the change. |
| Worker startup fails with a shared-provider mismatch | Compare both the installed `~/.claude-code-router/ccr_fallback_policy.py` and derived provider definitions with reviewed source. Deploy the module and clear stale bytecode only if it is outdated. |
| Config edit has no effect | CCR loads config at startup. Restart the listener when it is idle. |
| Tools are unreliable after malformed visible text | Confirm the current binary and transformer are active, then inspect router logs and a fresh client rollout. A self-reported model is not route proof. |
