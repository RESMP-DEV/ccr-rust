# Changelog

All notable changes to CCR-Rust will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Recording rules

- Keep `Unreleased` current.
- Record routing, protocol, operator workflow, dependency, and validation changes.
- Summarize the effect of syncs or upstream pulls instead of pasting commit logs.

## [Unreleased]

- Behavioral oracle, boundary test suites, dead-code cleanup, and worker
  `zai,glm-5.4` promotion:
  - Added canonical behavioral oracle specification (`docs/behavioral-oracle.md`,
    31 invariants across 9 domains) and executable contract suites
    (`tests/oracle_routing_gp.rs` with 32 tests and
    `tests/oracle_parity_and_boundaries.rs` with 16 tests), plus real in-flight
    graceful shutdown drain tests in `tests/test_shutdown.rs`.
  - Fixed Anthropic `tool_result` request translation in
    `src/router/translate_request.rs` so `tool_result` blocks are stripped from
    the trailing user turn and tool_result-only turns no longer emit a phantom
    duplicate `user` message.
  - Promoted `zai,glm-5.4` to `workers.json` (`:3457`) primary and top
    `Router.dynamicOrder` weight (`baseWeight: 2.5`) in
    `scripts/ccr_fallback_policy.py` with updated tests.
  - Cleaned dead code and stale annotations across `src/` (reducing nonblank
    Rust SLOC to `71,405 / 71,533`), deduplicated shared test helpers into
    `tests/support/mod.rs`, removed uncompiled `src/mcp/catalog_test.rs` and
    `tests/mocks/claude_code_client.rs`, moved `tests/test_mcp_daemon.rs` to
    ephemeral ports, and added real assertions to
    `tests/provider_validation/validate_apis.py`.
  - Reconciled stale references across `AGENTS.md` and `docs/`.

- Pass 1A dynamic routing groundwork: added the `Router.dynamicOrder` config
  schema (`src/config/dynamic_order.rs`) with camelCase serde fields and
  strict dotted-path unknown-key rejection, weekday-aware tier-gate window
  overrides (`daysOfWeek`), bounded quota burn-rate telemetry, the Z.AI
  `file_snapshot` quota source, and the MiniMax M3 reasoning fix, with tests.
- Pass 1B dynamic tier ordering: added the deterministic utilization- and
  peak/off-peak-aware scorer (`src/router/dynamic_order.rs`) behind
  `Router.dynamicOrder` (default `enabled: false`). Each `tiers[]` entry keys
  on `provider,model` and can set `quotaSource`, `baseWeight`, `baseCost`,
  `cacheReadDiscount`, `targetUrgencyPctPerHour`, and UTC `costWindows`
  (`daysOfWeek`, `startHourUtc`, `endHourUtc`, `allDay`, effective
  from/until, `multiplier`, `baseCostOverride`). When enabled, the unpinned
  tail of each request's candidate list is reordered by a deterministic
  composite of base weight, effective unit cost, fresh quota headroom,
  burn-down urgency, rolling burn-rate damping, and a bounded KV-cache
  stickiness bonus; direct and strict pins stay in front, and missing or
  stale quota telemetry is neutral rather than failing closed. Added
  `GET /v1/routing/state`, covered by the same `AUTH_PORT` middleware as
  `/v1/usage`, exposing quota-source freshness, per-tier score breakdowns,
  cumulative routing counters, and a bounded 200-decision ring buffer.
- Pass 2 shared fallback policy adoption: `scripts/ccr_fallback_policy.py`
  now derives `workers.json` with primary `zai,glm-5.3-flash`, the explicit
  tier order `zai,glm-5.3-flash` → `minimax,DeepSeek-Flash` → `zai,glm-5.4` →
  `minimax,MiniMax-M3.1-Flash`, `stickySessions` (`enabled`, `ttlMs`
  3600000), and an enabled `Router.dynamicOrder` covering all four worker
  tiers. The worker DeepSeek-Flash gate keeps its reserve floors but drops
  the static 15%/15% off-peak `promoteToFront` promotion and adds
  `daysOfWeek` windows so dynamic scoring owns worker ordering. Every derived
  consumer now carries `Router.policySha256`; `check`/`sync` validate
  generated configs with `ccr-rust --config <path> validate` (fail closed on
  a nonzero exit, `validator_unavailable` when no binary is found) and attest
  each registered listener's live `/health?details=1` `policy_sha256` with a
  short timeout. Updated `docs/shared-fallback-policy.md` and repinned
  `MACHINE_POLICY_INTEGRITY_SHA256`.
- Added `scripts/ccr_json_contract_audit.py` and the `ccr-json-contract-audit`
  wrapper (`install -m 755 scripts/ccr-json-contract-audit
  ~/.local/bin/ccr-json-contract-audit`). `probe` sends a contradictory
  `response_format: json_schema`
  request whose nonce keys differ from the prompt keys, so a reply carrying
  the schema keys proves enforcement and a reply carrying the prompt keys
  proves the model merely followed the prompt; it validates the full schema
  (keys and types), records served-model fallback and unknown labels, refuses
  redirects, and refuses a bearer token over non-loopback HTTP. `scan`
  classifies prompt-only, `json_object`, `json_schema`, and tool contracts,
  scopes validation to the file that makes the LLM call, and `audit` combines
  both, treating a failed probe as inconclusive rather than proof of a dropped
  schema. Live 2026-12-20 on
  `127.0.0.1:3458/v1`: both requested routes enforced the schema, with
  `minimax,MiniMax-M3.1-Flash` served by `glm-5.4`. The Anthropic Messages
  translation still drops `response_format`, so prompt-only with validation
  remains the correct contract on that path.
- The Codex live-catalog scrub now removes polling guidance by content instead
  of by marker. The previous patterns only recognised a clause after a
  semicolon and a sentence containing the word `poll`, so guidance in any
  other shape survived, and the marker-based pass signal let `--check` report
  a clean catalog while the anti-pattern was still in the base instructions
  that every derived entry inherits. The scrub now works clause by clause
  over the paragraph, keeps the layout of the text it does not remove,
  protects the managed rules block that names the anti-pattern, and reports
  the residue it cannot remove, so `--check` stays honest.
- MiniMax tier gates no longer shrink prompt eligibility with remaining quota.
  Every `minimax,*` gate (`DeepSeek-Flash`, `MiniMax-M4`,
  `MiniMax-M3.1-Flash` on all consumers) now uses the published 1,000,000-token
  model context window as its `maxPromptTokens` guard and drops
  `maxPromptTokensAtFullQuota` from base gates and window overrides. Once the
  quota reserve floors pass, requests with large Codex prompts (observed
  190K-324K tokens) are served on MiniMax instead of being gated out and
  surfacing a synthetic 429 when Z.AI is out of quota. `MACHINE_POLICY_INTEGRITY_SHA256`
  is repinned.
- The shared policy now publishes `cacheReadDiscount: 0.2391` for the `zai`
  provider, derived from Z.AI's GLM-5.4 Coding Plan credit multipliers
  (cached input 1.1 / input 4.6). The previous protocol default 0.10
  understated cached-input cost 2.39x and made the Codex local-epoch
  break-even gate under-compact cached history. `MACHINE_POLICY_INTEGRITY_SHA256`
  is repinned; routes, consumers, quota sources, and other providers are
  unchanged.
- `ccr-rust status` no longer treats a `/health` 200 as proof the API is
  usable: it now probes `/v1/latencies` and reports a reachable-but-
  unauthenticated listener distinctly from a healthy one. `--client-api-key`
  (env `CCR_CLIENT_API_KEY`) authenticates the probe, `--liveness-only`
  skips it, and a 401/403 from the authenticated API exits nonzero instead of
  printing the error body as `Latencies`.
- `ccr-rust doctor` now reports unexpanded credential references instead of
  aborting when referenced environment variables (for example
  `CCR_ZAI_API_KEY`) are unset: the human and `--json` reports name the
  config path, JSON pointer, and missing variable, the listener probe still
  runs (including with `--skip-providers`), and `serve`/`validate` keep the
  fail-closed credential gate.
- Split the oversized `router/streaming` hotspot files into focused modules
  (`pump.rs`, `wrap.rs`, `anthropic/{mod,events}.rs`,
  `openai_translated/{mod,flush}.rs`, `tests/{mod,anthropic,events,
  translated}.rs`) with no behavior change, and re-pinned the Rust SLOC
  ratchet at the measured post-split counts (total 68,341).
- `/v1/responses` Anthropic-to-Responses stream usage translation
  (`anthropic_usage_to_responses_usage` / `merge_anthropic_usage`) now includes
  `cache_read_input_tokens` and `cache_creation_input_tokens` in
  `input_tokens` and `total_tokens` while keeping
  `input_tokens_details.cached_tokens = cache_read_input_tokens` and preserving
  `cache_creation_input_tokens` across output-only `message_delta` updates
  without double-counting.
- Tier-gate `reasoningPolicy.compactionMaxEffort` now accepts `"inherit"` or
  `null` to disable the compaction cap, in both the base policy and a UTC
  `windowOverrides` policy (an omitted override field still preserves the base
  value). The omitted-field default stays `low`; a disabled cap serializes as
  `"inherit"`. This is an explicit tier-gate decision and is not derived from
  `effortInCacheKey`. The Z.AI `glm-5.4` and `glm-5.3-flash` gates in
  `scripts/ccr_fallback_policy.py` now set `"compactionMaxEffort": "inherit"`
  (policy integrity pin recomputed), because clamping a compaction request to
  `low` changed the effort-keyed KV-cache prefix; MiniMax gates keep `low`.
- The MiniMax transformer now recognizes `MiniMax-M4` (and `MiniMax-M4.*`)
  explicitly: it applies the same native Anthropic-style adaptive `thinking`
  normalization as M3, leaves the model name unchanged, and no longer falls
  into the unknown-model branch that injected `reasoning_split: true`.

- Hardened `/v1/responses` streaming and provider error translation:
  non-200 HTTP responses (including `429`) are preserved before streaming,
  incomplete stop reasons map to `response.incomplete`, Anthropic error frames
  map to `response.failed`, and mid-stream upstream reads emit a structured SSE
  error and close cleanly.
  A mid-stream upstream read error in the OpenAI-compatible chat streaming
  translation no longer emits a `data: [DONE]` terminal, so clients do not
  read the truncated, errored stream as a normal completion, and the
  client-visible SSE error frame now carries the fixed generic message
  `upstream stream read error` instead of the raw transport error text, which
  could disclose internal upstream URL or host details; the full error is
  logged server-side.

- MiniMax transport-corruption detection now matches all four observed
  spellings of the provider delimiter: with and without the `U+200B`
  zero-width marker, in the full form and in the truncated head form. A
  delimiter only counts as corruption when it is transport-shaped (the whole
  frame is the artifact, the marker carries its zero-width marker, or the
  marker is glued to transport-artifact characters such as quotes and
  brackets), so an assistant message that merely mentions the delimiter in
  technical prose is no longer discarded. The rule applies to
  assistant-history request sanitization, non-streaming response content, and
  stream text deltas. Detection is per frame because the transformer is
  stateless, so a delimiter split across two consecutive stream deltas is not
  recognised.

- Fixed the streaming think-tag parse position, the fallback of a rejected
  streaming frame, and the per-stream state snapshots:
  - `ThinkTagTransformer` now emits the visible text that precedes a `<`
    before it handles the tag, the partial tag, or the literal `<` branch,
    so text such as `before <think>x</think>after` or `a < b` is no longer
    dropped.
  - The held-back text of a stream is flushed on the terminal frames
    (`finish_reason`, `content_block_stop`, `message_stop`) when the stream
    is not inside a thinking block; text held inside a thinking block stays
    dropped.
  - The parse position of an Anthropic content block is keyed by the content
    block index and released on `content_block_stop`, so two blocks of one
    message no longer share the held-back text or the thinking state.
  - The OpenAI and GLM stream state is keyed by the `index` of the choice
    (with the array position as the fallback for a chunk without an index),
    so reordered or sparse choice indexes no longer mix the state of two
    choices.
  - The OpenAI-protocol stream falls back to the untransformed frame when a
    transformed frame no longer parses as an OpenAI chunk, and rolls the
    mutated transformer state back with it, so a frame the client never
    receives cannot advance the parse position of a stateful transformer.
  - A frame snapshot now covers only the stream keys the frame touches
    instead of cloning and replacing the whole per-stream state map.

- Fixed the streaming frame handling reported by the OpenRabbit review:
  - A `message_stop` frame no longer carries a flushed `text` field. When it
    arrives before the `content_block_stop` of a block, the pending text of
    that block is delivered as a `content_block_delta` and the block is
    closed before the message terminal, so no delta arrives after the message
    ended and no pending text is lost.
  - The OpenAI-to-Anthropic translated stream no longer runs the
    transformer chain a second time on the translated Anthropic events;
    the chain already ran on the OpenAI chunk, so the second pass applied
    the transformers twice to the same content.
  - The rollback handle of a tracked streaming frame now stays alive until
    the frame reaches the client: a client disconnect on the translated
    event or on the passthrough frame rolls the transformer state back
    instead of committing it.
  - A per-stream GLM transformer instance keys its state by a constant
    stream key instead of the response `id`, so an upstream proxy that
    varies or omits the `id` between the chunks of one stream no longer
    resets the think-tag parse position. A shared instance still isolates
    concurrent streams by `id`.
  - A transformer that fails on a streaming frame now rolls the chain state
    back inside the error path, so a caller that drops the returned rollback
    handle cannot commit failed-frame state.
  - `apply_frame_str_tracked` returns the original frame for an empty chain,
    matching `apply_frame_str`.

- Resolved the remaining review findings on the config/CLI work:
  - `config.example.json` now gates the tier that the example actually
    configures: the `tierGates` key is `minimax,MiniMax-M2.7`, matching the
    `minimax,MiniMax-M2.7` entry in `Router.tiers`.
  - `--max-streams` help text and `docs/cli.md` now state that `0` sets the
    GP normalization capacity to the active stream count plus one (9 active
    streams give an idle ratio of 0.1) instead of calling it unlimited
    capacity.
  - The shipped-example config test and the unexpanded-client-key test now
    share one environment lock, so the `${CCR_CLIENT_API_KEY}` placeholder
    expansion in the example configs can no longer race the rejection
    assertion.
  - `Router.webSearch` tag stripping now scans the text once instead of
    rescanning the remaining suffix per tag, and it only removes whitespace
    after a leading routing marker, so inline or trailing tags keep their
    separator (`latest[search] ` + `news` stays `latest news`).

- Added OpenRabbit to the local anomaly scan. The scanner now probes the
  OpenRabbit listener on `127.0.0.1:8791` at `/healthz`, reads the OpenRabbit
  job queue from `~/.local/state/openrabbit/openrabbit.sqlite3` in
  read-only mode alongside the ocr-poller queue, and reports a missing or
  retired queue as absent rather than as a scan failure. The ocr listener on
  `:3458` and the ocr-webhook listener on `:8787` are unchanged, and
  `openrabbit` is allowlisted for `restart-wedged-listener`.
- Addressed two review findings from the 2026-12-15 audit:
  - The `ccr_rejected_streams_total` metric help text now reads
    "Reserved: no concurrent stream cap is enforced; 0 unless restored from a
    legacy snapshot", because metric persistence restores the counter from
    stored snapshots.
  - `Router.webSearch` tag stripping no longer trims the whitespace that
    separates adjacent Anthropic text content blocks, so `[search] latest `
    followed by `news` stays `latest news` instead of `latestnews`. String
    content is still trimmed as before.


- Fixed router resilience and observability in `src/router/mod.rs`:
  - Admission deferral is now rate-limit-shaped: terminal exhaustion with only
    429s and/or deferred tiers synthesizes `429 Too Many Requests` with a
    `Retry-After` floor (>= 1s) instead of masking exhaustion behind `503`;
    pure `401`/`402`/`404` cascades still surface `503`.
  - Open `EndpointAuthOrMissing` (`401`/`402`/`404`) circuits are skipped
    silently without fail-open hammering and without suppressing terminal 429
    synthesis (`CircuitBreaker::is_endpoint_auth_or_missing_open`).
  - Fast deterministic rejections (`401`-`404`) and `429`s disarm the attempt
    latency timer instead of recording a full-timeout failure EWMA sample.
  - The synchronous tiktoken BPE request-token estimation moved into
    `spawn_blocking`, and per-tier pre-request audits reuse the cached
    component estimate instead of re-running BPE per tier.
  - Every response carries `x-ccr-request-id`; successes also carry
    `x-ccr-served-route` (`provider,model`); logs include the request id and
    optional `x-ccr-worker-run-id` inbound header.
  - Terminal failures now name the route the request reached last in
    `x-ccr-served-route` as well: the synthesized 429, the fail-mode plugin
    rejection, and the exhausted-cascade 503.
  - The terminal 429/503 `details` array uses one field vocabulary for every
    entry: `route` (the full `provider,model` route), `tier_name` (the
    configured display name), `reason`, and `retry_after_ms` for rate-limited
    routes.
  - The provenance headers now separate the two unavailable reasons:
    `x-ccr-rate-limited-tiers` names only true 429 routes, the new
    `x-ccr-deferred-tiers` names the admission-deferred routes, and the new
    `x-ccr-exhausted-tiers` names the union.
  - A cascade that failed for mixed reasons (one tier 429, another 500) still
    returns 503, and now keeps the rate-limit breakdown in `details` instead
    of dropping it.
  - Request-token estimation skips every base64 `data:` URI, not only
    `data:image/` payloads, so binary attachments (PDF, video, audio) no
    longer cost a full BPE pass.
  - Terminal response contracts were tightened in `src/router/terminal.rs`:
    `x-ccr-rate-limited-tiers` and `x-ccr-deferred-tiers` are now omitted
    when no route was observed for that reason, instead of publishing an
    empty list; `x-ccr-exhausted-tiers` remains the always-present union.
    Admission-deferred `details` entries carry the same
    `retry_after_ms: null` field as rate-limited entries, so clients can
    parse the array without branching on the reason. A strict-model refusal
    (503, `strict_model_unavailable`) now reports `type: "api_error"`,
    while a generic exhausted cascade keeps `type: "server_error"`.

- Fixed three Kilo review findings on the local delegation docs:
  `docs/worker-inspection.md` now requires a non-zero `--print-timeout` for
  judgment-tier `agy` calls (never `0`/`0s`, which waits indefinitely) and the
  judgment-tier test asserts it, the `--parent-sessions` description again names
  `agy-ccr-worker` and the full `LAUNCHER_COMMANDS` launcher set that
  `scripts/ccr_worker_usage.py` counts, and the delegation-policy pointer test
  is scoped to the `## Delegation policy` section and checks the linked
  `[AGENTS.md](../AGENTS.md)` form instead of a bare substring match.

- Kept the in-repo delegation contract after deduplicating the generic policy
  text: `AGENTS.md` now summarizes the bounded brief contract, the untrusted
  worker-report authority boundary, and parent-only diff and acceptance
  verification, names `hydrogen-foreman` at
  `~/.gemini/config/agents/hydrogen-foreman.md`, and keeps the `:3457`,
  `:read-only`, `--write-workspace`, `--owned-path` (a receipt contract, not a
  sandbox), `--no-network`, exact run ID, and `next_cursor` contract pinned.
  `docs/worker-inspection.md` regains the `#judgment-tier-sub-agents` section
  with the `agy` model pins, `--effort`, `--print-timeout`,
  `--disable-slash-commands`, worktree, and permission controls, and
  `scripts/test_worker_delegation_docs.py` asserts those contracts instead of
  pointer substrings.

- Fixed dispatch error classification, native `/v1/responses` embedded-429
  tracking, and non-streaming OpenAI usage fallback:
  - `CircuitBreaker` (`classify_http_status`) now classifies HTTP `408` as
    `Timeout` so a single transient timeout counts toward `failure_threshold`
    instead of immediately opening the route as `EndpointAuthOrMissing`, and
    removed the dead `408` arm from `embedded_or_stream_failure_kind`.
  - Native `/v1/responses` passthrough (`preserve_responses_response`) now
    runs `check_body_for_embedded_error_with_tracker` so HTTP 200 bodies with
    `status: "failed"` and `rate_limit_exceeded` (or deterministic rejections
    and non-envelope errors) record 429 backoff/metrics and cascade instead of
    recording success and returning HTTP 200, while non-rate-limit `failed`
    tracking envelopes remain preserved; added pre-commit streaming parity in
    `precommit::evaluate_sse_frame` for `response.failed` events carrying
    rate-limit or deterministic rejection payloads.
  - Non-streaming OpenAI dispatch now falls back to `local_estimate` for
    input tokens and `(content_len / 4).max(1)` for output tokens whenever
    upstream `usage` is omitted or zeroed, calling `record_usage`,
    `verify_token_usage` (with raw upstream tokens), and `record_cost` and
    exposing the fallback estimates on the translated response `usage` object.
  - Removed the unreachable 429-passthrough arm in `handle_messages_scoped`
    and the dead `extract_normalized_usage` / `NormalizedUsage` helper.

- Documented the live rate-limit tier behavior that the 1.3.0 entry no longer
  describes: dispatch records every 429 as a tracked failure (rate-limit hit,
  per-tier 429 backoff, and retry metrics), skips the remaining retries for
  that tier, and cascades to later eligible tiers. When every candidate tier
  is rate-limited, the router returns the terminal 429
  `rate_limit_exhausted_response` with per-tier `x-ccr-tier` details and the
  maximum observed `Retry-After` hint; HTTP 503 with `server_error` is
  returned only when non-rate-limit failures (5xx, timeouts) exhaust the
  tiers.

- Corrected documentation and validation-gate drift: `docs/architecture.md`
  now names the real fallback-policy test runner
  (`python3 -m unittest scripts/test_ccr_fallback_policy.py`) and the actual
  auth port `:3459` (the `:34590` typo is gone); `docs/plugins.md` labels the
  minimal `jq` example as an inline snippet instead of the nonexistent
  `examples/plugins/identity-demo.sh` and points at the shipped plugin
  scripts; `docs/cli.md` documents the `plugins` subcommand with its `--json`
  option. The `shellcheck` quality gate now lints every tracked `.sh` file in
  the repo via `git ls-files` instead of a hardcoded two-file list, with a
  static fallback for exported trees, and `scripts/test_quality_matrix.py`
  asserts that coverage so a new shell script cannot silently skip the gate.

- Dependency and security posture refresh: removed unused direct dependencies
  (`colored`, `env_logger`, `flate2`, `hex`, `num_cpus`, `once_cell`,
  `smallvec`) from `Cargo.toml` with the regenerated lockfiles, updated
  `osv-scanner.toml` and `deny.toml` reviewed advisory exceptions (chrono,
  humantime, lru, paste), migrated `ignoreUntil` to `effectiveUntil`, and
  refreshed `docs/dependency-security.md` and `docs/quality-matrix.md`
  accordingly.

- Fixed `maxtoken` transformer option handling and bare-entry defaults:
  `TransformerRegistry::create_with_options("maxtoken", ...)` now honors
  `only_if_missing` (preserving any existing `max_tokens` instead of clamping
  higher client limits down) and `override_if_higher` (`true` raises only when
  configured is higher; `false` always sets the configured value; omitted
  preserves legacy capping), and bare `"maxtoken"` entries in `build_chain`
  instantiate with the 65536-token default instead of being skipped.
- Fixed `openai-to-anthropic` non-streaming response handling so already
  Anthropic-shaped responses (lacking `choices`, carrying `type: "message"`,
  and holding a `content` array) pass through unchanged rather than failing.
  Arbitrary payloads that merely carry a `content` array are no longer
  forwarded as Anthropic responses.
- Made `maxtoken` transformer options strict: a present-but-malformed or
  out-of-range `max_tokens`, a non-boolean `only_if_missing` or
  `override_if_higher`, and the combination of `only_if_missing` with
  `override_if_higher` now fail configuration validation instead of silently
  falling back to the 65536-token default.
- Wired `TransformerRegistry::validate_entries` into `Config::from_file`
  validation (`ccr-rust validate`, `start`, and `doctor`) across provider and
  model-override transformer lists (including configured/drop-in plugins), so
  unknown transformer names fail configuration validation instead of silently
  skipping at runtime.
- Removed the unwired duplicate `src/transform/deepseek.rs` and
  `src/transform/maxtoken.rs` implementations and repointed tests at the
  registered `ccr_rust::transformer` implementations.
- Corrected the delegation and tier-gate documentation after review. The
  MiniMax M4 tier gate now names its reserve floors (`minIntervalRemainingPct:
  15.0`, `minWeeklyRemainingPct: 10.0`, tapering to 5.0 at interval reset)
  separately from its promote thresholds (`promoteMinIntervalRemainingPct:
  50.0`, `promoteMinWeeklyRemainingPct: 20.0`). Offline read-only and scoped
  write briefs now show `--no-network` explicitly because worker network access
  is on by default. The `Workers:` definition in
  `docs/shared-fallback-policy.md` matches AGENTS.md and
  `docs/worker-inspection.md` and now names the Antigravity `agy-ccr-worker`
  run. `scripts/ccr_worker_usage.py` recognizes `agy-ccr-worker` as a launcher
  for `--parent-sessions` attribution. The worker consumer's
  `sensenova-vision,sensenova-6.8-flash-lite` direct-only seat is documented.
  `docs/local-operation.md` now says the MiniMax promote thresholds hold, and
  the `scripts/ccr_worker_usage.py` module docstring enumerates
  `agy-ccr-worker` alongside the other launchers it recognizes.

- Fixed OpenAI-protocol streaming to run the response transformer chain on
  every frame before translation: each OpenAI chunk and each passthrough
  JSON frame are now transformed, and a failing or malformed transform falls
  back to the original frame with a debug diagnostic instead of tearing down
  the stream. Translated Anthropic events are forwarded as the translator
  produced them, without a second transform pass over the same text. The
  dead end-of-stream synthetic aggregate transform was removed.
- Extended `ThinkTagTransformer` to strip complete `<think>`, `<thinking>`,
  and `<reasoning>` blocks from OpenAI `message`/`delta` content and
  Anthropic SSE `text_delta` text, not only Anthropic `content[].text`.
- Isolated stateful transformers per stream: `TransformerChain::fresh_for_stream`
  clones chains with fresh state at stream start and in `TransformerRegistry`
  lookups, so concurrent streams can no longer poison each other's reasoning
  classification. A fresh per-stream `GlmTransformer` or `ThinkTagTransformer`
  keys its `<think>` parse position by a constant stream namespace plus the
  choice index, so an upstream proxy that varies or omits the chunk `id`
  cannot reset it; a shared instance keeps keying by chunk `id`, and a
  missing `id` uses a namespace of its own instead of sharing a slot with a
  literal `@unkeyed` id. Both maps stay bounded at 1,024 streams.
- Made think-tag stripping stateful across streaming frames: a `<think>`
  (or `<thinking>`, `<reasoning>`) tag split across deltas, and the reasoning
  content between an opening and a closing tag, no longer reach the client
  through the OpenAI `delta` path or the Anthropic `text_delta` path. The
  parse position is tracked per stream, per choice, and per Anthropic content
  block in a bounded map.
- Delivered the text a transformer held back for a possible tag instead of
  dropping it: it is flushed at `finish_reason`, at `content_block_stop`,
  when `[DONE]` arrives with no `finish_reason` chunk, and on clean EOF,
  always as a `content_block_delta` before the block is closed, while text
  held inside a thinking block stays dropped and the stop reason of the
  stream is left unchanged. When `message_stop` arrives before
  `content_block_stop`, the held-back text of every block is delivered and
  that block is closed before the message terminal, and the Anthropic
  passthrough frames of the OpenAI-protocol route use the same handling.
  The flushed text travels in out-of-band `FrameFlush` metadata separate from
  the JSON payload (with SSE `event:` fallback when JSON `type` is absent),
  so a raw upstream stop frame that carries a `text` or extension field is
  forwarded unchanged and is never turned into visible assistant text.
- Estimated the output tokens of an OpenAI-protocol stream from the original
  upstream chunk when the provider reports no usage, so a transformer that
  strips reasoning no longer zeroes the estimate.
- Made a rolled-back streaming frame leave no trace in a stateful transformer:
  the snapshot of a frame now covers the eviction and the recency order of the
  bounded state maps as well as the active Anthropic message id, eviction runs
  when a frame is committed instead of while it is being transformed, and the
  chain restores the snapshots of a repeated transformer in reverse order so
  the state returns to the earliest one.
- Isolated streaming frames per transformer: a transformer that does not
  understand the frame shape (for example `openai-to-anthropic` on a
  streaming chunk) is skipped for that frame instead of failing the whole
  chain, and the remaining transformers still run. A transformer that fails
  still falls back to the original frame, and the state of the other
  transformers is rolled back so a failed or rejected frame cannot leave a
  stateful transformer (for example GLM) with an advanced parse position.
- Replaced the per-frame context-free transformer warning with debug
  diagnostics that name the transformer and the error, so a permanently
  mismatched transformer no longer floods the log.
- Hardened the GLM stream state on shared instances: the parse position is
  evicted least-recently-used instead of first-in-first-out, the choice index
  is part of the stream key, and a response without a usable `id` uses an
  explicit unkeyed slot instead of colliding with a keyed stream.

- Fixed configuration loading, CLI reporting, and `Router.webSearch` routing
  found during the 2026-12-15 code audit:
  - Fixed `config.example.json` by moving `_comment` annotations out of the
    `Router.quotaSources` and `Router.tierGates` maps onto `Router`-level keys,
    and extended `example_config_tests` to validate the root
    `config.example.json` alongside `examples/*.json`.
  - Fixed `Router.webSearch`: `WebSearchConfig` now uses `camelCase`
    deserialization (with a `search_provider` alias), `[search]`/`[web]` tag
    detection and stripping support Anthropic text content-block arrays, and
    tags are stripped only when an enabled search provider routes the request.
  - Added Clap `#[command(version)]` so `ccr-rust --version` and `-V` succeed,
    and updated `ccr-rust version` feature output to reflect the compiled
    `Cargo.toml` feature flags (`dashboard`, `gp`, `memory-graph`, `sindexer`,
    `telemetry`).
  - Updated `--max-streams` / `CCR_MAX_STREAMS` CLI help, startup log,
    `README.md`, and `docs/cli.md` to state accurately that `max_streams` is a
    GP router feature normalization scale rather than an enforced concurrent
    stream cap; documented `ccr_rejected_streams_total` as reserved/always-0
    for persistence compatibility and removed dead `record_rejected`,
    `record_request`, `record_request_duration`, and `mod frontend`.

- Added observability and a compaction default to dynamic reasoning
  modulation. Every per-attempt policy evaluation now increments
  `ccr_reasoning_policy_evaluations_total` with bounded `tier`, `protocol`,
  `outcome`, `reason`, `requested_effort`, `effective_effort`, `attempt`, and
  `request_kind` labels; concrete effort, thinking-budget, and
  thinking-disable changes increment `ccr_reasoning_policy_changes_total`.
  The applied log line now records the same request kind and attempt class.
  Context compaction is detected from Codex
  `x-codex-turn-metadata.request_kind == "compaction"` and from Claude Code's
  final-user-message summary prompts. Every reasoning policy now defaults
  `compactionMaxEffort` to `low`, configurable per policy and per UTC window,
  because compaction is a lossy handoff where high effort tends to overthink a
  mechanical summary.

- Activated the Tetra vLLM loopback tunnel on 2026-12-11 with user
  authorization and repointed `scripts/tetra_vllm_tunnel.sh` from Tetra
  `127.0.0.1:8317` to `127.0.0.1:30001`, where the live server now serves
  `Qwen/Qwen4-35B-A3B` (the local half stays `127.0.0.1:18317`). The
  `tetra-vllm` provider remains registered but unrouted because its model list
  still names the retired `deepseek-ai/DeepSeek-V4.1-Flash` service.

- Enabled per-route circuit breaking (`CircuitBreaker`) by default in server
  startup (`src/main.rs`) and hardened stream/request accounting:
  - Routes start `Closed`, open immediately on endpoint auth/missing statuses
    (`401`/`402`/`404`) or after 3 consecutive transport, `5xx`, or
    timeout failures (including HTTP `408`) with exponential cooldown (`15s` base, `120s` max), and
    allow a single `HalfOpen` probe once cooldown expires. Caller/policy `4xx`
    (`400`/`403`/`422`) and embedded context-window rejections never trip the
    breaker.
  - Cascade routing skips actively `Open` and occupied-probe routes, stops
    same-tier retries when the circuit opens, gates hedge launches on live
    breaker admission, and fails open to the shortest-cooldown eligible route
    only when every non-rejected, non-rate-limited route is cooling.
  - Added `EwmaTracker` initial failure seeding with a finite uncapped ceiling,
    single-count `ActiveStreamGuard` accounting, and client-facing SSE
    `ActiveRequestGuard` lifetimes across `/v1/messages`, `/v1/chat/completions`,
    and `/v1/responses`.

- Removed two dead tiers from the shared fallback chain on 2026-12-09, and
  taught the anomaly monitor to report them as capacity-unavailable instead
  of letting them look healthy:
  - `zai-alt,glm-5.4` left `MACHINE_ROUTE_CHAIN` because the Z.AI weekly
    window behind that second key is exhausted until 2026-12-12 11:25. The
    router's own stderr logs record 669 attempts between 2026-12-07 and
    2026-12-09 with 466 rate limits and no success.
  - `local35,/Users/kearm/models/Qwen4-35B-A3B-MLX-GPTQ-MXFP4` left
    `MACHINE_ROUTE_CHAIN` because the resident server cannot start while
    torch-guard raises `LocalTorchBlockedError` inside
    `importlib.util.find_spec("torch")` during the `transformers` import, so
    `127.0.0.1:8082` refused all 1,099 attempts in the same window.
  - Both providers stay registered but unrouted. The restore condition of
    each is recorded in the new `MACHINE_REGISTERED_NOT_ROUTED` map in
    `scripts/ccr_fallback_policy.py`, and a new policy gate rejects a
    registered-not-routed provider that appears in the route chain.
  - The remaining tiers keep their order and definitions. The policy body
    changed only in its routes list, so the integrity pin moved from
    `b1b6497666665d125fa43a6ecf4695f438d96747aef0995483dbd8b953bc9072` to
    `3931d619190962dff79aa7111db3ec55a6a7374d37f9cd92fcdfaadd155b020f`.
  - `scripts/ccr_anomaly.py` gained two capacity checks: a registered
    provider that no route references and whose endpoint refuses the
    connection is reported as `capacity_provider_endpoint_refused`, and a
    provider whose every recorded outcome since its last success is a rate
    limit is reported as `capacity_tier_continuously_rate_limited`. Both are
    severity-high findings carrying `capacity: unavailable`.

- Fixed Gemini (`gemini-4-hydrogen`) custom tool round-trips, Anthropic
  `thinking` forwarding, and `tool_use` stop-reason mapping:
  - Converted inbound Responses `"type": "custom"` tools (such as
    `apply_patch`) to `{input: string}` function tools on OpenAI-compat and
    Anthropic upstreams, normalized `"type": "custom"` `tool_choice` entries,
    wrapped custom tool history `arguments` as `{"input": ...}`, and unwrapped
    `input` back into `type: "custom_tool_call"` items on streaming and
    non-streaming `/v1/responses` outputs.
  - Stripped Anthropic `"thinking"` fields in `normalize_gemini_openai_request`
    for `generativelanguage.googleapis.com` OpenAI-compat upstreams.
  - Mapped OpenAI `finish_reason: "stop"` with `tool_calls` to Anthropic
    `stop_reason: "tool_use"` across streaming and non-streaming `/v1/messages`
    responses.
  - Integration coverage added in `tests/test_gemini_thought_signatures.rs`
    (`custom_tool_apply_patch_round_trip_streams_custom_tool_call_and_replays_history`,
    `messages_gemini_strips_thinking_and_maps_stop_with_tool_calls_to_tool_use`).

- Added a true per-request cascade deadline (`Router.requestDeadlineMs`,
  `src/config/types.rs`) on 2026-12-07. Per-tier `streamFirstEventTimeoutMs`
  budgets only bounded each attempt, so a fully hung nine-tier cascade summed
  past the review profile (600 + 600 + 5 * 120 = 1800 s) with no total cap,
  since `retrySweeps.maxHoldMs` exempts the first cascade. The new deadline is
  validated to clear the largest per-tier first-event budget, clamps every
  attempt's budget to the remaining time (streaming first-event and a
  per-request reqwest timeout for non-streaming), clamps the re-sweep cooldown,
  and stops the cascade between tiers. `scripts/ccr_fallback_policy.py` now
  writes `requestDeadlineMs = 1800000` (the review profile budget).
  Integration coverage is in `tests/test_retry_sweeps.rs`
  (`request_deadline_bounds_a_hung_first_cascade`,
  `request_deadline_allows_a_fast_healthy_response`). Deployment requires a
  rebuilt binary, a policy sync, then an idle-gated listener restart.

- Fixed Codex `/v1/responses` fallback onto Gemini (`gemini-4-hydrogen`)
  parallel tool-call SSE and trailing assistant-turn rejections:
  - Added `OpenAiToolSlotTracker` (`src/router/types.rs`) and wired it through
    `translate_stream_chunk_to_anthropic`, `stream_response_translated`, and
    `ResponsesStreamConverter` so indexless or colliding `delta.tool_calls`
    with distinct `id`s stay in separate slots instead of concatenating JSON
    arguments (`trailing characters at line 1 column N`).
  - Validated accumulated `tool.arguments` in `ResponsesStreamConverter::finish()`
    before emitting `response.output_item.done` so a failed tool stream never
    commits a preceding assistant message into Codex history.
  - Guarded `normalize_gemini_openai_request` (`src/router/dispatch/provider_overrides.rs`)
    to strip empty no-op trailing assistant turns and append a continuation
    user turn when a Gemini request still ends on a non-tool-call assistant turn
    (`"Requests ending with a model turn are not supported."`).
- Removed the launcher-level Qoder primary lane. `ccr-worker` now runs every
  worker on the governed MiniMax-first CCR chain, with no separate primary.
  The lane code (`qoder_lane.py`, `qoder_write.py`) and its tests were
  removed from `ccr-worker-launcher`; the launcher keeps `--no-qoder-primary`
  as an accepted no-op so existing callers keep working, and `--owned-path`
  validation moved into `worker.py` as a receipt contract rather than an
  isolated-worktree write lane. The `qoder_primary_requested`,
  `qoder_bypass_reason`, and `qoder_attempt_outcome` receipt fields, the
  `Qoder:` human-rendering line, and the `qoder_lane` usage counters were
  removed from the inspector and from `ccr-worker-usage`. The archive of the
  removed lane lives on B550 at
  `/home/kearm/backups/qoder-lane-20261207T072647Z/`.
- Promoted `minimax,MiniMax-M4` to the front of the main and auth candidate
  order for friendly-alias requests (`promoteToFront: true`) with a 100K prompt
  ceiling, keeping the 50% 5h / 20% weekly MiniMax reserve floors so the
  M3.1-Flash workers keep headroom. Explicit `provider,model` pins and
  `strict:` requests stay pinned. Live-verified on :3456 and :3461: a `glm-5.4`
  alias request was served by `MiniMax-M4`.
- Fixed Codex `/v1/responses` fallback onto OpenAI Chat Completions and Gemini
  `/v1beta/openai/chat/completions` (`src/router/dispatch/provider_overrides.rs`):
  - wraps flat Responses-style `{"type": "function", "name": ...}` tools and
    `tool_choice` into standard Chat Completions `{"type": "function", "function": ...}`,
    flattens `namespace` tool arrays, and drops non-function Responses-only tools
    (`custom`, `web_search`, etc.);
  - strips Responses-only `previous_response_id` on `ProviderProtocol::Openai`
    dispatches;
  - on Gemini OpenAI-compatible endpoints (`generativelanguage.googleapis.com`),
    maps unsupported `reasoning_effort: "max"` to `"xhigh"`, injects Google's
    documented `extra_content.google.thought_signature = "skip_thought_signature_validator"`
    on cross-provider assistant `tool_calls` lacking a signature, and wraps
    non-JSON-object `function.arguments` strings (e.g. Codex `apply_patch`) in
    `{"input": ...}`.
  - SLOC total re-pinned to `47621` in `scripts/check_sloc.py` with no hotspot
    changes.

- Removed `minimax,MiniMax-M4` from the shared fallback chain and off the
  `glm-workers.json` primary, seated it on `config.json` and `config-auth.json`
  strictly behind both Z.AI tiers (`zai,glm-5.4` -> `zai,glm-5.3-flash` ->
  `minimax,MiniMax-M4`) so primary sessions fall over to M4 only when Z.AI is
  out (keeping it direct-only on `glm-workers.json` and absent from
  `ocr-reviewers.json`), and restored `minimax,MiniMax-M3.1-Flash` as the
  flat-rate task-worker primary and shared cloud tier ahead of `zai,glm-5.4`
  (~15-17x more tokens per MiniMax quota unit than M4). Live calibration on the
  legacy MiniMax Token Plan Max measured the M4 budget at ~$3.20/5h (~$32/week)
  versus ~$10.90/5h (~$109/week) on M3.1-Flash. Also fixed `derive()` in
  `scripts/ccr_fallback_policy.py` to overwrite `ccr-primary` on primary
  rotation instead of preserving a stale alias via `setdefault`. The governed
  five-route shared chain is now `zai,glm-5.3-flash`,
  `minimax,MiniMax-M3.1-Flash`, `zai,glm-5.4`, `gemini-api,gemini-4-hydrogen`
  (last cloud fallback ahead of local because it is paid per query), and the
  resident `local35,/Users/kearm/models/Qwen4-35B-A3B-MLX-GPTQ-MXFP4` server on
  `127.0.0.1:8082` (it replaced `local27,qwen3.8-27b-mxfp4` as the final
  crawl-back on 2026-12-04; the 27B provider stays registered for explicit
  pins); `glm-workers.json` defaults to `minimax,MiniMax-M3.1-Flash`,
  `config.json`/`config-auth.json`/`ocr-reviewers.json` keep `zai,glm-5.4`,
  and the policy integrity pin is
  `e620d19b0f4d8a5dfd84a1b82da80cbbc8fbd733cb7db016d6f657ce53b2f1f0`
  (current after the M4 promotion above).
  Evidence: `evidence/m4-judgment-direct-only-20261204.md`.

- Removed `strata-b550,qwen3.8-flash-next-coder` from the automatic shared
  chain to uplift the sub-agent floor. Strata is a one-in-flight FIFO server
  with a 16384-token context and cannot hold the observed 77K-token worker
  shape; `local27,qwen3.8-27b-mxfp4` has 262144 context and remains the free
  crawl-back. The Strata provider stays registered but unrouted, so an
  explicit pin still resolves. The five-route chain is
  `gemini-api,gemini-4-hydrogen`, `minimax,MiniMax-M4`, `zai,glm-5.3-flash`,
  `zai,glm-5.4`, and `local27,qwen3.8-27b-mxfp4`; the policy integrity pin is
  recomputed to
  `69ba4874956bfe4b68f83acfcac8d04d0505fb583b4466a68437d244d3bf55ef`.
  Verification: `ruff check` on both owned script files passes (exit 0), and
  all 45 `PolicyTests` in the fallback-policy suite pass (exit 0) under
  `uv run --no-project python -m unittest discover -s scripts -p
  'test_ccr_fallback_*.py' -k PolicyTests`; the sandboxed worker could not
  bind the suite's `127.0.0.1` test listeners (7 tests, 10 setUp errors), so
  the exact discover command and the live routing surface remain unverified
  here. Evidence: `evidence/strata-floor-removal-20261204.md`.
- Replaced the M4-first shared chain with a per-use routing design. The shared
  chain is now `gemini-api,gemini-4-hydrogen`, `minimax,MiniMax-M4`,
  `zai,glm-5.3-flash`, `zai,glm-5.4`, and `local27,qwen3.8-27b-mxfp4`.
  The main, auth, and OCR consumers keep `zai,glm-5.4` as their primary; the
  worker consumer `glm-workers.json` uses `minimax,MiniMax-M4` as its primary
  and adds `zai,glm-5.3-flash` as its only additional route.
  `minimax,MiniMax-M3.1-Flash` is removed from every route and from the
  `minimax` provider's model list, and that provider gains a `modelMap` that
  rewrites an explicit `MiniMax-M3.1-Flash` pin onto `MiniMax-M4`, because
  dispatch matches provider names rather than model membership. The `zai`
  `modelMap` no longer rewrites `glm-5.3-flash`, so that model is a real route
  rather than an alias for `glm-5.4`; `glm-5.3` and `glm-5.3-flashx` are still
  rewritten onto `glm-5.4`. The policy integrity pin is recomputed for the
  latest five-route body (see the Strata removal above).
  Verification: `uv run --no-project python -m unittest discover -s scripts
  -p 'test_ccr_fallback_*.py'` passes 52 tests (OK, exit 0),
  `uv run --no-project ruff check scripts/ccr_fallback_policy.py
  scripts/test_ccr_fallback_policy.py` passes (exit 0), and
  `uv run --no-project python scripts/ccr_fallback_policy.py preflight --json`
  exits 0 with no failures. `sync --json` changed all four consumers,
  `check --json` reported `changed: []`, and idle-gated restarts of the main,
  worker, auth, and ocr listeners all reported health true. Live served-model
  proof: port 3457 served `MiniMax-M4` for the worker route, port 3456 served
  `glm-5.3-flash` for `zai,glm-5.3-flash`, and an explicit
  `minimax,MiniMax-M3.1-Flash` pin served `MiniMax-M4`.
  A dispatch-level M3-family guard in `canonical_model_name`
  (`src/router/dispatch.rs`) closes the alias hole that the single
  `MiniMax-M3.1-Flash` `modelMap` key cannot cover: an M3-family request
  resolves to `MiniMax-M3.1-Flash` only when the provider lists that id in
  `models`, otherwise to the provider's first configured model, or to the
  requested name when the provider has no models. A provider-level `modelMap`
  still resolves first and wins over the guard, so the governed provider's
  explicit `MiniMax-M3.1-Flash` pin keeps its rewrite while `MiniMax-M3`,
  `minimax-m3`, `MiniMax-M3.1`, and `MiniMax-M3.1-Flash-Preview` now resolve
  to `MiniMax-M4` instead of serving the removed model.
  The dispatch canonicalization tests moved to
  `src/router/dispatch/tests.rs` to hold `src/router/dispatch.rs` at 1818
  nonblank lines, and the Rust SLOC ratchet is re-pinned to a measured total
  of 47288 with a dated 2026-12-04 comment naming the guard and the test
  split. The default offline quality matrix passes all 12 checks on this
  change. Live served-model proof on the new binary through port 3456: the
  four M3-family aliases above plus `MiniMax-M4` all served `MiniMax-M4`, and
  `zai,glm-5.3-flash` served `glm-5.3-flash`. The worker, main, and auth
  listeners run that binary; the ocr listener never went idle for a restart
  and still runs the previous one. Evidence:
  `evidence/routing-per-use-redesign-20261204.md`; the superseded M4-first
  qualification stays in `evidence/minimax-m4-qualification-20261204.md`.
- Added `gemini-api,gemini-4-hydrogen` as a cloud fallback behind MiniMax in
  the shared chain; the 2026-12-04 per-use redesign moved it to the front of
  that chain. The provider uses the Gemini Developer API's
  OpenAI-compatible endpoint and leaves `reasoning_effort` dynamic per request;
  it sets no transformer and no static `force_reasoning_effort`. Verification:
  `uv run --no-project python -m unittest discover -s scripts -p
  'test_ccr_fallback_*.py'` passes 51 tests, and
  `uv run --no-project ruff check scripts/ccr_fallback_policy.py
  scripts/test_ccr_fallback_policy.py` passes. Live qualification:
  `ccr-fallback-policy preflight --json` returned `gemini-api` ok 200,
  `sync --json` updated all four consumers, `check --json` returned
  `changed: []`, and idle-gated restarts of main, worker, auth, and ocr all
  reported health true. An explicit router request served
  `gemini-4-hydrogen` with text `OK`.
- Removed `deepseek,deepseek-flash` and `meta,muse-spark-1.3` from the shared
  chain for now to reduce fallback noise. Their provider definitions and
  credentials remain registered but unrouted, so a dated re-approval restores
  them without rewiring keys. The chain was Z.AI, MiniMax, Gemini, Strata,
  and local27 across all four consumers, reordered as described above by the
  2026-12-04 per-use redesign; preflight reports `ok: true` with DeepSeek and
  Meta in `registered_not_routed`.
- Added strict exact-model routing so a caller can require the model it named
  and fail instead of falling back. A request opts in with the
  `x-ccr-strict-model: true` header or a `strict:provider,model` model string;
  `Router.strictDirect: true` makes every explicit route on the listener
  strict. A strict request collapses the candidate list to the resolved
  `provider,model` route, so a 429 or 5xx cannot be answered by MiniMax or
  another fallback tier; same-tier retries and retry sweeps still retry the
  same model. Bare model ids resolve through `modelAliases` first, and a strict
  request that names no route fails with 400 instead of using the default
  chain. `strictDirect` and `ignoreDirect` are rejected together at config
  load. Responses on the strict path carry `x-ccr-strict-model: true`.
  Verification: `cargo test --all-features --locked --test test_routing strict_`
  passes 15 tests, including in-list pins, 429 fail-closed behavior, the
  `strict:` prefix, alias resolution, `strictDirect`, and the config-load
  conflict.
- Made delegation and receipt discipline tool-enforced. The `ah-require-toolbelt`
  PreToolUse gate blocks raw shell that duplicates a cataloged tool, `ah search`
  and `ah tool` expose retrievable definitions, and `agent-receipts` records
  parent/child provenance with a Stop hook that blocks unreceipted changes. The
  worker guides now keep the split in briefs and receipts instead of emitting a
  visible decomposition ledger or policy markup.
- Recorded the served model and reasoning volume per request. `record_usage`
  now carries the canonicalized wire model and the provider-reported reasoning
  token count, and emits one log line per call naming tier, served model, input,
  cached input, output, and reasoning, so an operator can prove which model
  answered instead of inferring it from the requested route. Adds
  `ccr_reasoning_tokens_total{tier}` and
  `ccr_served_model_requests_total{tier,served_model}`; reasoning is counted as
  a labeled subset of output and is never subtracted from it. The metrics are
  in-process Prometheus counters and reset on restart; they are not persisted.
  The existing `x-ccr-tier` response header and `/v1/usage` are unchanged.
- Closed the last path that still served GLM-5.3, and forced every governed
  lane onto GLM-5.4. `Provider.models` turned out to be an advertisement
  rather than an access control: an explicit client pin such as
  `zai,glm-5.3` was dispatched to that provider with that model id on the
  wire, and the retired model answered it. Measured on the live listener,
  `zai,glm-5.3`, `zai,glm-5.3-flash`, and `zai,glm-5.2` were each answered by
  the named upstream model, and the OCR review poller was running its
  `glm-5-3-flashx` profile against `zai,glm-5.3-flash`.
  `Provider.model_map` is the new mechanism: a per-provider map from a
  requested model id onto the upstream model id, deserialized from the JSON
  key `modelMap`, applied in `canonical_model_name` before the built-in
  MiniMax pinning. That function is the single place the wire model id is
  chosen for the OpenAI passthrough, the Anthropic-compatible, and the
  Responses protocol paths. Load-time validation rejects a map target the
  provider does not list and rejects an entry that maps a model onto itself.
  The deployed Z.AI provider now carries
  `{"glm-5.3": "glm-5.4", "glm-5.3-flash": "glm-5.4", "glm-5.3-flashx": "glm-5.4"}`,
  and every consumer primary moved to `zai,glm-5.4`: the scoped worker drops
  its MiniMax primary and the OCR lane drops its OpenRouter primary, while
  MiniMax and OpenRouter stay in the shared chain and as a direct-only seat,
  so an exhausted Z.AI window degrades a lane instead of ending it. The OCR
  review poller pin moved to `zai,glm-5.4` to match. Verification: with the
  installed binary and a mock upstream that records the model field it
  received, requests for `zai,glm-5.3`, `zai,glm-5.3-flash`,
  `zai,glm-5.3-flashx`, and `zai,glm-5.4` all arrived as `glm-5.4`; all four
  listeners report `ok` and advertise `glm-5.4` only. Evidence:
  `evidence/glm54-cutover-20261123.md`.
- Made `zai,glm-5.4` the canonical Z.AI coding-plan model in the governed
  fallback policy, superseding GLM-5.3 and GLM-5.3 Flash. The `config.json`
  and `config-auth.json` primaries now serve `zai,glm-5.4`, the shared Z.AI
  chain tier moved from `zai,glm-5.3-flash` to `zai,glm-5.4` for the worker
  and OCR lanes, and the `zai` provider registers `glm-5.4` next to the
  superseded ids, which stay registered but unrouted so a dated re-approval
  restores them without rewiring credentials. Derived aliases follow the
  tiers: the bare `glm-5.4` id and the stable `ccr-primary` handle point at
  `zai,glm-5.4`, and a stale `glm-5.3` alias is dropped rather than left
  pointing at a route the router no longer serves. GLM-5.4 was qualified
  live on the exact Responses endpoint CCR uses: a two-color PNG probe
  returned `left=red, right=blue` and `left=green, right=yellow`, while
  `glm-5.3` answered the same image with a text-only refusal. Evidence:
  `evidence/glm54-vision-qualification-20261123.md`. The Codex catalog
  builder now takes its metadata donor from the `glm-5.4` entry and retires
  the GLM-5.3 slugs; a live catalog without a real `glm-5.4` entry fails the
  sync with a structured error instead of cloning GLM-5.3's context window
  and modalities onto a slug nobody measured. The machine policy integrity
  pin is recomputed to
  `b90d82e5dcc12ea370fd11551466e0219f04e6ae4582f0f4863a2d5f0b768104`.
- Cordoned `tetra-vllm` as registered but unrouted for the GLM-5.4 rollout.
  The provider definition, credential reference, single-flight limits, and
  prepared tunnel assets remain intact, but no generated consumer route can
  dispatch to Tetra until live host authorization, the SSH tunnel, credential
  resolution, and endpoint health are restored together. This avoids making a
  currently unavailable guest endpoint the final route behind the new primary.
- Added an objective per-model benchmark harness for the local CCR HTTP API.
  `python3 scripts/ccr_model_benchmark.py --models zai,glm-5.4` sends a fixed
  five-scenario suite (exact instruction following, strict JSON conformance, a
  deterministic Python bug fix whose returned snippet is executed locally, a
  multi-step arithmetic word problem, and a two-color vision question) to an
  explicit route, repeats it, and writes one scorecard per route to
  `build/reports/model-benchmark/<slug>.json`. Each run records pass or fail,
  TTFT, wall time, output and input tokens, error class, and output text
  length; each route aggregates accuracy, median TTFT, median wall time,
  tokens per second, stability, and failure rate, with correctness kept
  separate from speed. The vision scenario is skipped with an explicit reason
  for routes that are not declared vision-capable, the code-fix scenario is
  skipped under `--no-exec` instead of executing returned snippets, and
  `--dry-run` parses the whole suite without contacting the router. The
  harness is Python standard library only, changes no Rust, routing, or
  configuration, and its offline tests run inside the existing Python helper
  gate. It measures this fixed suite on this machine and network path; it does
  not measure general model quality and does not prove which route suits a
  real workflow.
- Recorded tier provenance in the per-model benchmark harness so a scorecard
  no longer credits fallback output to the requested model. The transport now
  captures the `x-ccr-tier` and `x-ccr-rate-limited-tiers` response headers
  that CCR already emits, every run record and every serialized scorecard run
  carries them, and each route's scorecard gains a `summary.tier_provenance`
  block with the requested provider, the counts of runs served by another
  provider, the counts of runs that observed rate limited tiers, the
  combined contaminated-run count, the served-tier histogram, and a `clean`
  flag that is true only when no run was contaminated and every attempted run
  reported its served tier. A run with no served tier is counted as unknown
  provenance rather than as a fallback, and the exit code contract and the
  scorecard schema are unchanged, because the new fields are additive. A
  clean per-model comparison should use a single-tier listener or inspect
  the served-tier fields: a multi-tier listener answers the requested model
  only while that model serves the request, so accuracy measured across a
  fallback window describes the chain that served it rather than the
  requested model.
- Exposed Qoder lane fields in `ccr-rust workers list` and `workers show`.
  List entries and show detail now carry `engine`, `served_route`,
  `model_identity`, `qoder_primary_requested`, `qoder_bypass_reason`, and
  `qoder_attempt_outcome` from the saved launcher receipt; absent fields, or
  fields with unexpected types, stay `null`, so legacy receipts keep working.
  Human output adds one compact `Qoder:` line that names served, fallback,
  bypass, requested, not-requested, recorded, or not-recorded lane state, and
  list output annotates runs only when Qoder evidence exists. These are
  recorded receipt values, not live provider verification.
- Extended `ccr-worker-usage` telemetry for Qoder outcomes and interactive
  Codex parents. `qoder_lane` counts receipts with a non-empty
  `qoder_primary_attempt` as `attempted`; `served` counts an attempt whose
  receipt records `engine` as `qoder` or a `served_route` that is `qoder` or
  `qoder`-prefixed (begins with `qoder,`), and `fell_back` counts every other
  attempted receipt, so `attempted` equals `served` plus `fell_back`.
  `outcome:<value>` counters preserve the recorded attempt outcome, `attempted`
  remains the total attempt count, and `eligible_not_attempted` covers receipts
  that requested Qoder without recording an attempt or bypass reason. A Qoder
  success bypasses the listener, so listener tier counters cannot show it. The
  opt-in `--parent-sessions --sessions-root` mode scans local Codex JSONL
  rollouts from `codex-tui` originators and reports per-session cwd, turns,
  tool and shell calls, `codex-ccr-worker` and `create_thread` launches,
  ledger-bearing assistant messages, and a `native_child` flag derived from the
  first `task_started` event: a `user` `turn_attribution.turn_trigger` marks a
  root parent, while an absent or null trigger marks a native child. Aggregates
  add `root_parent_sessions`, `native_child_sessions`, and
  `native_child_tool_calls`; `sessions` still counts every selected `codex-tui`
  rollout, and `sessions_with_no_worker_launch` counts only root parents, so
  `create_thread` child rollouts are no longer mistaken for roots. It is
  metadata-only and never stores or prints user prompt text.
- Closed the parent-only escape hatches in the worker-delegation contract:
  path, symbol, and entry-point discovery is a bounded read-only worker brief,
  source audit, patch authoring, test running, log and evidence collection,
  and drafting findings are worker work, every actionable user turn starts a
  fresh split before progress-making tools, and `Parent-only:` is an explicit
  closed list.
  `create_thread` and native Codex child tasks are never a delegation
  mechanism; `Workers:` means `codex-ccr-worker` or the named judgment tier.
  Qoder ineligibility selects another worker lane instead of parent work:
  command-requiring verify or repair briefs pass `--no-qoder-primary`, while
  offline source audits and scoped patch generation use Qoder first. The
  doc-enforcement tests pin the new wording.
- Added Qoder bypass-reason reporting to `ccr-worker-usage`: it aggregates each
  receipt as `qoder_bypass_reasons` in text and JSON output. A Qoder attempt is
  reported as `attempted`; otherwise the launcher's bypass reason is used, and
  legacy receipts without attempt or reason evidence are `not_recorded`.
- Documented the private split contract in the worker-delegation guides and
  shared fallback policy: the split lives in briefs and receipts, never in the
  conversation; mixed tasks split into a network fetch, offline Qoder analysis
  or exact-path scoped writes, and parent acceptance. The Qoder lane is stated
  uniformly as `DeepSeek-Flash` / `dfmodel`.
- Updated the documented launcher-level Qoder primary to DeepSeek V4.1 Flash:
  `DeepSeek-Flash` / `dfmodel`, with maximum reasoning. The launcher owns this
  identity and strict model-usage validation; it remains outside shared fallback
  policy.
- Added Elliot's Tetra vLLM service as the final shared rescue tier behind
  local27. The OpenAI-compatible endpoint stays loopback-only on Tetra and is
  reached through a KeepAlive LaunchAgent that owns the named SSH forward
  `127.0.0.1:18317 -> tetra:127.0.0.1:8317`. The governed provider is
  single-flight, non-thinking, and injects a missing 32768-token output limit;
  it never claims ownership of the remote guest engine.
- Documented the installed launcher-level Qoder primary lane for scoped
  worker delegation. Fresh offline briefs and offline read-only resumes first
  request Qoder `Qwen4-Max-Preview` (`qmodel_latest`) with maximum reasoning;
  clean results bypass CCR while every other path retains the governed
  MiniMax-first `Router.tiers` chain. Qoder deliberately remains outside shared
  fallback policy because it is an agent CLI, not an HTTP provider. It has no
  synthetic attempt-count budget; local concurrency, task deadlines, explicit
  opt-out, and real provider errors govern execution.
- Extended the launcher-level Qoder lane to narrowly scoped writes. With
  `--write-workspace` plus one or more `--owned-path` declarations, the
  launcher runs Qoder in an isolated git worktree with Read/Glob/Grep/Write/
  Edit, no Bash or network, and copies only the declared paths back;
  out-of-scope or deleted paths are rejected and the worker falls back to the
  MiniMax-first chain. Read-only briefs keep the original Read/Glob/Grep
  contract, and parent Qoder Agent SDK environment variables are sanitized
  before the CLI starts.
- Documented the opt-in judgment tier for delegated sub-agents: Gemini 4 Argon
  through the Antigravity CLI (`agy`), separate from the bulk
  `codex-ccr-worker` lane. The tier sits outside `Router.tiers` and the shared
  fallback policy, is pinned per call by model and effort, and leaves the
  decision with the parent; it is not a bulk work tier. The code-review bot's
  Gemini 3.8 Flash (`gemini-3-8-flash`) profile is being retired, and Gemini 4
  Argon is not a substitute for that review volume. Availability and
  schema-constrained output were live-qualified on 2026-10-24.

- Fixed long-context turns failing every tier when the primary is rate-limited.
  A provider's `maxInflightTokens` budget was applied as a hard per-request
  ceiling, so a request larger than the whole budget (for example a 675K-token
  Codex turn against MiniMax's 250K collision budget) was refused locally even
  when the route was idle; with Z.AI's 5-hour window exhausted and the smaller
  tiers unavailable, every sweep failed and the client got a 503 that ended the
  turn. Admission now lets an oversized request run alone when nothing is
  reserved on that route, and the solo reservation blocks concurrent acquires
  until it completes. Live-qualified on the main listener: a 308,594-token
  request was admitted on the first MiniMax attempt and returned 200 in 27s.

- Removed MiniMax's static prefill-token budget and stopped cross-tier
  rate-limit pacing from stalling deferred work. The 250K `maxInflightTokens`
  budget (briefly 1.2M) assumed deferred large prefills could fall into a
  healthy chain; while Z.AI's 5-hour window was exhausted, deferral became
  queueing and 400-560K Codex turns serialized MiniMax behind one request.
  The governed MiniMax provider now has no token budget: count AIMD bounds
  request concurrency, and a sweep with any admission-deferred route uses the
  jittered base cooldown instead of another tier's rate-limit window.
  Rate-limited tiers keep their own per-route backoff.
- Stopped dropping the tail of a streamed tool call. The Anthropic-upstream to
  chat-completions translation discarded every frame that arrived after the
  upstream `message_stop` or a `[DONE]` marker, and never called the decoder's
  end-of-stream flush, so a final `input_json_delta` carrying the closing brace
  was thrown away while the stream still reported success. Measured live on the
  Responses path: 22 of 36 requests returned arguments that did not parse, and
  all 22 had lost the upstream usage event, while all 7 requests that parsed
  had kept it. The translation now separates "terminal seen" from "done
  emitted", forwards late argument frames, emits `[DONE]` once at stream end,
  and flushes the decoder at every end-of-stream branch including idle timeout
  and upstream read error. Anthropic clients now get a `content_block_stop` for
  every open block, a null `stop_reason` instead of a fabricated `end_turn` when
  no finish reason arrived, a single `content_block_start` per tool index, and
  an `event: error` when accumulated arguments are not valid JSON. A Responses
  client now gets `response.failed` with
  `invalid arguments for function call <name>: <error>` instead of a
  `response.completed` carrying truncated arguments. The SSE decoder also
  reports discarded frames, resynchronises exactly after the next blank line,
  accepts a bare-CR final terminator, and refuses to emit a truncated
  multi-line tail. `src/sse.rs` and `src/router/streaming.rs` became directory
  modules with unchanged public paths. Evidence:
  `evidence/sse-decoding-root-cause-and-terminal-fix-20261126.md`, harness
  `build/reports/sse-audit/harness`.

- Added runtime transformer plugins. The `Plugins` config section declares
  external executable transformers (`command`, `args`, `timeout_ms`, `env`,
  `stages`, `on_error`) and `~/.claude-code-router/plugins` is scanned for
  drop-in executables, restoring the Node.js router's plugin extensibility
  without recompiling. Plugins speak a stdin/stdout JSON protocol with
  `CCR_STAGE`/`CCR_PLUGIN_NAME` context, register in both transformer
  registry construction paths with built-in names taking precedence, are
  validated at config load alongside every other entry-point gate, and are
  inspectable through the new `ccr-rust plugins [--json]` command. The
  default `on_error` is passthrough with a warn log; timed-out plugins are
  torn down by process group. See docs/plugins.md and examples/plugins/.
- Exposed Qoder lane fields in `ccr-rust workers list` and `workers show`.
  JSON output now carries `engine`, `served_route`, `model_identity`,
  `qoder_primary_requested`, `qoder_bypass_reason`, and
  `qoder_attempt_outcome`, with absent or wrong-typed legacy values serialized
  as `null`. Human output adds a compact `Qoder:` lane line that distinguishes
  served, fallback, bypass, requested, not-requested, recorded, and
  not-recorded receipts. These are saved launcher values, not live provider
  verification.
- Closed the parent-only escape hatches in the worker-delegation contract:
  path, symbol, and entry-point discovery is a bounded read-only worker brief;
  source audit, patch authoring, test running, log/evidence collection, and
  drafting findings are worker work; every actionable user turn starts a fresh
  `Workers:`/`Parent-only:`/`Terminal budget:` ledger; and `Parent-only:` is a
  closed list. `create_thread` and native Codex child tasks are never
  delegation mechanisms. Qoder ineligibility selects another worker lane rather
  than parent execution: command-bearing verification or repair briefs pass
  `--no-qoder-primary`, while offline audits and scoped patch generation use
  Qoder first.
- Extended `ccr-worker-usage` with real Qoder outcome classification and an
  opt-in Codex parent-session audit. Receipt telemetry now reports `served`,
  `fell_back`, `outcome:<value>`, and `eligible_not_attempted`, with
  `attempted = served + fell_back` while `qoder_bypass_reason` values keep
  their own counters; `--parent-sessions` scans local rollout
  metadata only to count launcher delegation, native `create_thread` child
  delegation, ledgers, tool calls, and root parents without storing or printing
  prompt text.
- Added a visible parent decomposition ledger (`Workers:`, `Parent-only:`,
  `Terminal budget:`) to the repository and worker guides, and pinned the
  launcher-level Qoder lane identity as DeepSeek V4.1 Flash
  (`DeepSeek-Flash`, internal key `dfmodel`). Mixed tasks keep live web or
  account access with the parent or a network-authorized worker, then send
  offline digestion and scoped patches to Qoder while the parent runs
  acceptance.
- Extended `ccr-worker-usage` to report Qoder-lane adoption in text and JSON:
  a recorded `qoder_primary_attempt` counts as attempted, otherwise a recorded
  `qoder_bypass_reason` is counted by reason, and receipts with neither field
  count as `not_recorded`.
- Added an opt-in `memory-graph` cargo feature that exposes an
  `open_related_nodes` memory tool: it opens the named entities plus everything
  reachable from them within `depth` hops (default 1) along relation
  direction, using a bounded breadth-first traversal inside the memory tool
  over the same entities and relations as the other memory tools. With
  `depth: 0` it returns exactly what `open_nodes` returns; cycles, self-loops,
  repeated names, unknown names, and dangling relations never loop. Default
  builds, the existing memory tools, and the persisted `memory.json` format are
  unchanged. Build it with `cargo build --release --features memory-graph` or
  `cargo install --path . --force --features memory-graph`.

- Fixed deterministic DeepSeek 400s on replayed tool-loop history. The DeepSeek
  Anthropic endpoint rejects assistant turns that follow a `tool_result` turn,
  or that contain `tool_use`, yet lack a leading thinking block ("The
  `content[].thinking` in the thinking mode must be passed back"), which hit
  ~56% of DeepSeek attempts during Z.AI window walls because cross-provider
  spills replay GLM-served sessions with bare tool turns. The `deepseek`
  transformer now injects a placeholder leading thinking block into exactly
  those turns through one shared helper used by both registry construction
  paths (validated against captured live traffic: a failing 231-message
  request returned 200 after injection), and the governed policy wires it
  into the shared deepseek provider.

- Added Meta Model API (Muse) as the last cloud fallback tier for the main
  interactive, auth, and worker lanes, behind MiniMax, GLM-5.3 Flash, and
  DeepSeek and ahead of the local crawl-backs. The provider speaks the
  native Anthropic-compatible Messages endpoint at `https://api.meta.ai/v1`
  with Bearer authorization and the only-if-missing output-limit injection.
  Anthropic-surface parsing now understands `redacted_thinking` content
  blocks: previously a provider response containing one failed the typed
  parse in the Chat Completions handler and leaked the raw Anthropic envelope
  to OpenAI-surface clients; the blocks are now kept faithful for
  Anthropic-surface clients and dropped from OpenAI-surface serializations,
  matching the streaming path.

- Added metadata-only agent-tool telemetry. CCR counts each observed tool call
  and result once per process, buckets serialized definition, argument, and
  result sizes for native Anthropic and OpenAI-compatible traffic, and caps the
  tool-label set at 128 names before folding new series into `other`. The new
  `/v1/tool-metrics` endpoint and Prometheus series never retain or return tool
  payloads, and Redis persistence restores counters, histogram buckets, and
  averages across restarts.
- Specialized SenseNova support for image understanding instead of generic code
  review. The shared worker chain no longer contains SenseNova, and the
  code-review listener remains on its existing primary. A distinct
  non-thinking `sensenova-vision` provider is a direct-only seat on the worker
  listener: present in `Providers`, absent from `Router.tiers`, so generic
  worker fallback and code review cannot spend it. The new
  `force_adaptive_thinking` override emits the live API's required
  `thinking: {"type":"adaptive"}` marker alongside
  `reasoning_effort: none`, reducing the measured image-extraction probe from
  6.7s/446 completion tokens to 1.6s/72.
- Raised the Rust SLOC ratchet after moving provider request overrides out of
  the Dispatch hotspot into their own module, and re-pinned it around the
  merged token-aware admission code.
- Added a SenseNova Token Plan provider recipe using the existing OpenAI Chat
  protocol and `reasoning` field alias, with a dedicated example/config guide.
  The provider was live-qualified after the real key arrived and never placed
  in the code-review lane.
- Corrected the first SenseNova routing attempt after live measurements: the
  temporary generic fallback seat produced deterministic 400s on tool-bearing
  Codex traffic and had no quota advantage for review work. The final policy
  keeps SenseNova out of every fallback chain and exposes only a direct-only
  non-thinking vision/extraction seat on the worker listener.
- Added per-provider `maxInflightTokens` admission control. MiniMax 429s were
  measured (2026-10-22) as token-volume collisions: identical dispatch rates
  in minutes with and without 429s, ten concurrent small requests clean, and
  three ~150K-token prefills colliding. A route with a token budget defers a
  request when its pre-request estimate plus the route's reserved in-flight
  tokens would exceed the budget, cascading without an upstream attempt or an
  AIMD cut. The governed policy sets 250,000 for shared MiniMax.

- Made concurrent recovery snapshots race-safe. Each final snapshot name is now claimed with an exclusive lock before staging, so simultaneous listener activations cannot select or overwrite the same suffix.

- Fixed launchd-invoked Python helpers for the macOS system interpreter. `ccr-recovery` now uses the 3.9-compatible timezone API, `ccr-fallback-policy` imports with deferred annotations, and regression tests import both modules through `/usr/bin/python3` with the launchd PATH.

- Hardened listener activation and configuration recovery. Activation now
  captures and verifies a complete snapshot before restart, proves the listener
  is executing the installed Rust binary's vnode rather than only checking
  liveness, compares runtime tiers with its consumer config, and can optionally
  make one bounded low-effort completion with `--live-check`. Recovery snapshots
  now include the deployed recovery implementation as well as its local wrapper.
- Preserved signed interleaved thinking across Codex Responses tool loops.
  MiniMax thinking blocks remain hidden and ordered, their opaque signatures
  round-trip through Responses `encrypted_content`, adjacent reasoning/message
  function-call items are regrouped into one Anthropic assistant turn, and
  streaming signature deltas survive through the completed reasoning item.
  M3.1 also normalizes Anthropic `thinking.type: "enabled"` to the hosted API's
  `adaptive` spelling and preserves supported request metadata.
  GLM Chat responses retain Anthropic-shaped thinking blocks so their signed
  content is translated once by the shared OpenAI layer rather than dropped.
- Hardened worker recovery and authority handling. The inspector now prefers
  timestamped run directories for `latest`, excludes malformed manual
  directories from that selector, and surfaces launcher salvage evidence
  (`cwd`, brief path, partial report, changed-path count, and resume command)
  without marking a task verified. Usage summaries now include timestamped run
  directories whose receipts are absent instead of silently omitting them.
  Repository instructions now define worker reports as untrusted evidence
  rather than parent directives.
- Pinned generated Codex model metadata for GLM-5.3 to the provider-native
  `low`, `high`, and `max` reasoning labels with `max` as the default. This
  removes the advertised `xhigh` alias while preserving the live Coding Plan
  behavior that normalizes it to `max`.
- Added the keyed B550 Strata Coder service as a local coding crawl-back tier
  (`strata-b550,qwen3.8-flash-next-coder`) ahead of `local27`. The provider uses
  a ZeroTier-first localhost SSH tunnel with authenticated LAN and Strix-jump
  fallbacks rather than pinning a LAN address. It forces
  `reasoning_effort: none` so an omitted setting cannot consume the reply
  budget and limits the current FIFO engine to one in-flight request. Its
  16384-token context remains narrower than `local27`, so over-long requests
  can continue to the final resident tier.
- Added native DeepSeek (`deepseek,deepseek-flash`) back to the shared chain
  as the last cloud tier, directly ahead of the local model, by user direction
  dated 2026-10-21. A live probe authenticated and completed a real request, so
  the 2026-10-11 balance cordon is lifted. It matters because the local model
  prefills about 115 tok/s: when MiniMax and both GLM tiers were rate-limited,
  ~200k-token requests fell through to local and held the single backend for
  tens of minutes.
- Added the resident local Qwen3.8-27B MXFP4 MLX server as the final shared
  crawl-back tier (`local27,qwen3.8-27b-mxfp4`) by user direction dated
  2026-10-21. It sits after DeepSeek for the standard (`config.json`),
  interactive (`config-auth.json`), worker (`glm-workers.json`) and OCR
  listeners, so it only serves once every cloud tier has failed. The provider
  targets the streaming backend (`127.0.0.1:8081`) rather than the admission
  proxy (`:8080`, which rejects `stream:true`) and carries `maxInflight: 4` to
  match the proxy's backend bound. Receipt:
  `evidence/local27-final-fallback-20261021.md`.
- Clarified the scoped-worker delegation contract: every parent-created brief
  must be mechanically executable with one bounded outcome, exact ownership,
  acceptance commands, report evidence, and a stop condition. Ambiguous work
  is split or retained by the parent, while workers execute exactly one brief
  and neither decide their role nor decompose the assignment.
- Changed the governed CCR worker routing by user authorization dated
  2026-10-21: MiniMax M3.1 Flash is now the scoped-worker primary
  (`glm-workers.json`), and Z.AI GLM-5.3 Flash moved from the chain head to
  the final shared fallback. The Z.AI plan kept exhausting its monthly
  utilization window, so GLM Flash is only spent after MiniMax. Main/auth
  remain GLM-5.3 primary with the MiniMax and GLM Flash shared tiers; OCR
  retains its OpenRouter primary with the same shared chain. This is a
  source-policy change only: live deployment, listener restarts, and live
  completion verification are still required before the new order takes
  effect.
- Replaced the initial broad/size delegation heuristic with decomposition
  first: enumerate every task piece before work and send every piece that can
  carry its own bounded scope, ownership, acceptance check, and finish line to
  a worker, including a one-piece task. The parent may read only what the
  briefs need and retains conversation, cross-piece judgment, credentials and
  other irreversible actions, live-service coordination, tools unreachable by
  worker infrastructure, and final integration; size, file count, elapsed
  time, and effort already spent are not delegation criteria. The worker guide
  also records the compact XML brief contract and foreground-session launch
  pattern without raising the 12-worker ceiling.
- Added `scripts/ccr_worker_usage.py`, a read-only adoption summary that joins
  the worker listener's active-request and per-tier request metrics with local
  launcher receipt outcomes, timeout profiles, permissions, requested routes,
  and elapsed-time totals. It accepts `--runs-only` and `--listener-only` for
  partial-live diagnostics and never treats a requested route as served-route
  proof.
- Changed how a streaming response reports route health. A truncated
  upstream stream is no longer recorded as a clean route success, so a
  provider disconnect can no longer grow the AIMD admission limit or clear a
  route's rate-limit backoff. An OpenAI stream now requires `[DONE]` or a
  `finish_reason`, and an Anthropic stream requires `message_stop`.
- Changed active-stream accounting to an RAII guard, so the gauge is
  decremented exactly once on every exit path, including idle timeout and
  client disconnect.
- Fixed a provider-controlled `x-ratelimit-reset` value being able to
  overflow the reset-time computation and abort dispatch. An impossible
  horizon is now ignored.
- Fixed provider base-URL matching so a URL that merely ends with the
  endpoint text no longer suppresses the required path, and invalid
  configured `extra_headers` now fail at config load instead of being
  silently dropped.
- Changed the reported attempt count so an admission deferral, which
  launches no upstream request, is no longer counted as an attempt.
- Bounded the buffered bytes of one incomplete SSE frame, and made the
  decoder discard bytes through the next frame boundary after an oversized
  frame so a malformed frame tail is never forwarded as a new frame.

- Raised the repository quality standard and made it enforceable. The
  offline dispatcher now also runs Ruff format and lint over the shipped
  Python trees, `ty` type checks the helper scripts, and ShellCheck covers
  the tracked shell entry points; `ruff.toml` is the single source of truth
  for the Python rules. Dependency advisories are documented as a release
  gate with their own commands, since they need advisory-database access.
- Removed the GitHub Actions release workflow. The organization's Actions
  billing is intentionally unresolved, so CI and verification run locally
  and the release commands are documented in
  `docs/dependency-security.md`.
- Repaired the defects the wider checks exposed: unquoted shell expansion in
  the stress-test orchestrator, an unused `cleanup` handler warning, blind
  exception handling and formatting drift in the benchmark and provider
  validation helpers, missing explicit `check=False` on subprocess calls, and
  three type errors in the helper test suite.
- Updated the locked dependency graph to `rustls` 0.23.46 and `quinn-proto`
  0.11.19, clearing the RUSTSEC-2026-0346 through RUSTSEC-2026-0349 and
  RUSTSEC-2026-0338 through RUSTSEC-2026-0342 advisories.

- Removed the Qwen token-plan lane from every governed fallback chain and
  from the main/auth private seat, because the plan's monthly utilization
  window was exhausted and each dispatch paid a guaranteed refusal before a
  tier that could still serve. The provider, credential, endpoint, and
  `maxtoken` transformer stay registered so a dated re-approval restores the
  lane without rewiring; preflight reports it as `registered_not_routed`.

- Fixed retry-budget saturation synthesizing a terminal 429 before later
  fallback tiers were attempted. The budget now bounds retries of a tier,
  while each tier's initial failover attempt remains eligible; overflow stops
  retrying that tier, completes the current cascade, and suppresses further
  retry sweeps. Synthesized terminal 429s also include an `error.details`
  array and an `x-ccr-rate-limited-tiers` header naming every rate-limited
  route and its retry hint, while `x-ccr-tier` keeps its provider-name
  contract. Hedged parallel attempts remain budget-controlled.

- Documented that Claude Code through CCR stays opt-in per machine. The
  maintainer's Mac retired `claude-ccr` on October 19, 2026 because Claude Code
  there runs as a native Anthropic subscription client, so the guides now
  record that a client's global settings must not carry an `apiKeyHelper`, a
  localhost base URL, or a CCR model pin. Routing behavior is unchanged.
- Stopped `ccr-recovery` from restoring the retired `claude-ccr` wrapper. The
  wrapper left the recovery inventory, so a snapshot taken before the
  retirement now reports it as unmapped instead of writing the pre-retirement
  launcher back onto the machine and silently undoing the retirement.

- Added `ccr-recovery`, a governed snapshot/restore surface for consumer
  configs, credentials, launchd jobs, operator wrappers, tunnels, and Codex
  route metadata. Snapshots are hash-verified, restore defaults to dry run and
  writes atomically before re-parsing configs, restarts are idle-gated, and
  sanitized replication copies omit secret-bearing files entirely.
- Added `ccr-catalog-sync` to derive Codex metadata for the governed primary,
  Flash, Qwen, MiniMax non-preview, and dual Qwen DeepSeek routes, reject
  duplicate slugs, and snapshot before writes. Policy `sync` and governed
  launchers also take a pre-write recovery snapshot.
- Added a whole-body SHA-256 integrity pin to the machine fallback policy so a
  direct JSON edit cannot change an unconstrained field without a reviewed
  source change.
- Fixed `/metrics` returning an empty Prometheus exposition immediately after
  startup by materializing the idle request/stream gauges, keeping fresh
  listeners safe for `ccr-wait-idle`.
- Added `ccr-rust doctor`, a single read-only runtime diagnosis: it validates
  config including feature-dependent GP routing support, probes each provider's
  credential against its live model catalog using the same auth headers and
  canonical model ID the dispatch path sends, flags any configured model id
  the catalog no longer lists (catching a rotated or unlisted id such as a
  dropped `-Preview` suffix before it silently serves another deployment), and
  reports listener health and whether its in-memory tier order is stale versus
  the config file. Providers are classified `ok`/`no_catalog`/`error`; stale
  models warn without failing the run. The listener exposes routing details
  only through `/health?details=1`, preserving the content-free `/health`
  liveness contract.
  `--json`, `--skip-providers`, and `--timeout` are supported. The command
  issues no completions and never prints credentials or response bodies.

- Added a current OpenRouter free-inference example and operator guide. The
  catalog-checked routes include OpenRouter's free router, MiniMax M3.1 Flash,
  XingChen Xing4.0, NVIDIA Nemotron 3.5 Super VL/Lightning, Cohere North Mini
  Code, Poolside Laguna XS, and Inkling Small. The guide documents the
  account-wide free-tier 429 boundary and the agent `User-Agent` requirement
  used by some free endpoints.
- Split the Qwen DeepSeek fallback by exact served ID. Qwen's published
  current checkpoint is `deepseek-v4.1-flash-1017`, while the undated
  `deepseek-v4.1-flash` ID also remains live and self-reports separately.
  The governed chain now tries the dated checkpoint first and retains the
  undated deployment as its final fallback; both remain explicit catalog
  routes rather than silently aliasing one to the other.
- Hardened the Qwen Token Plan lane for Codex: Qwen requires Anthropic's
  `max_tokens` field, while Codex can omit it. The `maxtoken` transformer now
  supports `only_if_missing`, and the governed Qwen provider injects a 32,768
  output limit without changing a client's explicit lower cap. The shared chain
  also adds Qwen's stronger `qwen3.8-max` seat immediately after GLM-5.3 on
  main/auth, keeps Qwen Flash as the worker volume lane, and places Qwen
  `deepseek-v4.1-flash` after MiniMax as the last general fallback. MiniMax
  M3-family dispatch now canonicalizes legacy aliases and preview pins to the
  officially launched `MiniMax-M3.1-Flash` ID after live catalog and
  served-model checks.
- Added Qwen Token Plan routing as a governed credit lane. The provider uses
  the live-tested Anthropic-compatible `token-plan.maas.qwencloudapi.com`
  endpoint with an `sk-sp-` plan key, exposes the verified current model IDs,
  and slots `qwen,qwen3.8-flash` between the Flash volume tier and MiniMax
  final fallback so worker traffic no longer consumes the GLM-5.3 judgment
  seat. Replaced the stale request-quota Coding Plan guide with a Token Plan
  runbook covering the required `/v1`, response verification, thinking budget,
  authoritative `Asia/Shanghai`/UTC off-peak windows, Pacific-Time DST
  conversion, and cold versus cache-heavy lane selection.
- Restored the GLM-5.3-Flash and GLM-5.3 chain tiers and their consumer
  primaries (main/auth GLM-5.3, workers GLM-5.3-Flash), reversing the
  2026-10-18 quota cordon after its premise was disproved: the Z.AI monthly
  tool quota gates tool usage, not model completions, and GLM kept serving
  (the router completed thousands of GLM calls after the probe read
  4000/4000, and the ZCode app served GLM on the same plan). Completions
  stay limited by the rolling 5-hour prompt window and concurrency caps,
  with refusals cascading to the MiniMax final tier. Derived consumer
  configs now also expose a stable `ccr-primary` alias mapped to each
  listener's primary tier, so clients pinned to it follow routing changes
  without restarting long-lived sessions.

- Changed guidance-free 429 backoff to be starvation-aware. A 429 without a
  server Retry-After still paces a route for one second while the route keeps
  admitting requests (concurrency-style caps must not blanket-skip a partially
  available tier), but once a route has gone 20 seconds without any success
  the local backoff doubles per consecutive 429 up to the same 60s ceiling the
  Retry-After path uses. During the multi-hour 429 storms a coding-plan
  quota window produces (measured ~2,000 recorded 429s/hour at peak on
  2026-10-17), every incoming request otherwise paid one rejected round trip
  on the walled route before cascading. Any success resets escalation
  immediately, so recovery after the window rolls stays instant.
- Changed the shared fallback chain per the 2026-10-11 operator approval
  (deployed then, committed now): removed the expired `zai,glm-5.3-flashx`
  head after its coding-plan trial ended 2026-10-09, removed the GMI and
  DeepSeek tiers (unroutable today; both providers stay registered for dated
  re-approval), and repinned the worker listener primary to
  `zai,glm-5.3-flash`.
- Removed expired `glm-5.3-flashx` from the governed Z.AI provider catalog as
  well as the route chain, so local model listings no longer advertise an
  entitlement the coding plan cannot serve.
- Changed preflight to report registered-but-unrouted providers as
  `registered_not_routed` and skip probing them, so a dormant credential
  (an exhausted-balance provider awaiting top-up, say) cannot gate route
  changes nobody dispatches.
- Added derived bare-id aliases to governed consumers: every unambiguous tier
  model gets `<model>` → `<provider>,<model>` in `Router.modelAliases`,
  because the `/v1/models` listing advertises bare ids the router otherwise
  silently dispatches to `Router.default` (a requested
  `MiniMax-M3.1-Flash-Preview` was measured serving `zai,glm-5.3`). Operator
  alias entries are never overridden, and a model name two providers share
  stays unaliased.

- Added a receipt-writing offline quality dispatcher. The default matrix covers
  formatting, strict Clippy, all-features Rust tests, the no-default-features
  boundary, Python helpers, and the vendored GP package; opt-in LLVM coverage
  currently enforces a 75% line floor, and opt-in mutation diagnostics are
  configured for production source. Property tests now check SSE chunk
  reassembly and retry-backoff invariants.
- Added an idle-restart gate for local launchd listeners. It waits for two
  consecutive samples with both `ccr_active_requests` and `ccr_active_streams`
  at zero, so routine restarts no longer interrupt a live model round trip.
  The installed main and worker wrappers retain an explicit `restart-now`
  emergency override.
- Changed the dependency lock: `async-trait` 0.1.89 → 0.1.92 (pulls in `syn`
  3.0.6) so the `async_trait` expansion no longer trips the toolchain's
  `double_must_use` lint under `clippy -D warnings`; the same refresh replaces
  six deprecated `Atomic::fetch_update` calls with `try_update`, raising the
  de facto compiler floor to Rust 1.95+.
- Fixed the source-pinned shared policy script to match the live machine copy
  again after the GMI route change diverged from it. The MiniMax M3/M3.1
  compatibility transformer (`{"use": ["minimax"]}`) and the preflight
  probe-header merge (provider `extra_headers` ride on every probe with the
  credential instead of becoming standalone unauthenticated attempts) were
  applied to the installed policy script on 2026-10-08 without being committed;
  the 2026-10-09 GMI commit then resynchronized consumers from the repo copy,
  silently dropping the transformer and leaving the installed approval
  template rejecting the GMI route chain, which crash-looped every governed
  listener at restart. Both fixes are back in source with tests, the merged
  script is reinstalled, and consumers are resynchronized.
- Added the source-pinned GMI Cloud OpenAI-compatible fallback provider. The
  active route uses the unambiguous free `Qwen/Qwen3.8-Max-0902` deployment
  after the GLM tiers and before DeepSeek; the duplicate paid/free base Max ID
  is deliberately avoided because it returned account-balance 402 responses.
- Changed the live fallback-policy operator state to include the GMI provider
  and route. The new tier is synchronized to consumer files and live-qualified
  through a scratch listener; production activation still requires an idle
  listener restart.
- Changed Responses streaming conversion to also hold a trailing run of at
  least two double quotes at the end of assistant text until the turn's next
  item is known, complementing the quote-only prefix hold. The quote suffix is
  discarded when the same response contains a tool call (the provider prelude
  corruption observed from MiniMax) and emitted unchanged when text completes
  without a tool call.
- Added an operator-oriented MiniMax guide. It separates standalone provider
  setup, custom provider names, and the governed fallback-policy runbook; makes
  the exact preview model ID and explicit `minimax` transformer entry
  unavoidable; explains validation and idle restarts; and documents that
  service launchers import an installed copy of `ccr_fallback_policy.py`, not
  the Git worktree.
- Fixed MiniMax M3/M3.1 handling in the `minimax` transformer. Any model ID
  matching the M3 family (exact `MiniMax-M3`/`minimax-m3`, or any
  `MiniMax-M3.*` variant including `MiniMax-M3.1-Flash-Preview`) now takes the
  native Anthropic reasoning path: CCR injects `thinking: {type: "adaptive"}`
  and no longer adds the OpenAI-only `reasoning_split: true` that the
  unknown-model branch used to inject for M3.1.
- Changed MiniMax M3-family dispatch to canonicalize the requested model to
  `MiniMax-M3.1-Flash-Preview` before the transformer chain is built, because
  the protocol dispatch path overwrites the transformer's model field after
  transformation. Only MiniMax providers are affected; other providers
  and M2.x models are untouched. This pins the exact preview ID that upstream
  alias probing proved serves the requested model, instead of the ambiguous
  `MiniMax-M3.1-Flash` alias that silently serves `MiniMax-M3`.
- Added MiniMax malformed-output sanitization. Assistant history is cleaned
  before replay: text blocks that are quote-only or contain MiniMax transport
  control markers such as the provider's tool-call/invoke markers or an
  embedded NUL are removed
  while `tool_use` blocks and their tool-result pairing are preserved, and
  text-only malformed assistant turns are replaced with a visible
  `[MALFORMED_MINIMAX_OUTPUT_REMOVED]` placeholder. User content is never
  rewritten, so pasted examples survive. Complete Anthropic responses and
  `content_block_delta` streaming frames are cleaned by the same rules, and
  trailing double-quote artifacts at the end of otherwise valid text are
  stripped. Regression coverage reproduces quote-only text, marker text, the
  `MiniMax-M3.1-Flash` alias, and interleaved-whitespace quote suffixes.
  Validation: `cargo fmt`, `cargo test --lib --all-features --locked minimax`
  (25 passed), `cargo clippy --all-targets --all-features --locked -- -D
  warnings`, and `cargo test --all-features --locked` pass on branch
  `work/minimax-m3-compat`. Non-claims: unit and mocked integration coverage
  do not prove the live MiniMax endpoint is free of malformed output, and no
  billable provider call was made to verify this change.
- Fixed MiniMax M3 compatibility defects found in pull request #49 review. The
  MiniMax transformer was registered but never enabled, so adaptive thinking
  and malformed-output sanitization never ran in production; the shared
  fallback policy now pins `transformer: {use: [minimax]}` for the MiniMax
  provider and all four governed consumers carry it. Model-keyed configuration
  is now resolved against the requested route model instead of the canonical
  preview ID, so alias routes keep their per-model transformer overrides, and
  pricing falls back to the canonical ID. Malformed detection now matches the
  observed transport shapes (an embedded NUL, the provider delimiter, and
  tool tags carrying MiniMax's zero-width marker) so a legitimate answer that
  documents `<invoke name="write">` is no longer discarded. Streaming deltas
  keep ordinary whitespace and punctuation, since a quote-only fragment is
  legitimate mid-stream content; only confirmed transport corruption is
  cleared. The malformed-text placeholder is inserted when no visible text
  remains and no `tool_use` survives, so it can no longer displace a tool call
  or leak `thinking` content as visible text. Canonicalization also matches a
  MiniMax provider by name substring or MiniMax API host, so multi-credential
  setups such as the shipped `minimax-anthropic` example are pinned too instead
  of forwarding an ambiguous alias upstream. Dispatch canonicalization and pricing
  resolution now share one `is_minimax_provider_name` predicate so they cannot
  disagree about which providers are MiniMax.
- Changed shared fallback policy operation on the main workstation: the route
  order, registered listener files, consumer primaries, and shared provider
  definitions are pinned in source, so editing the derived JSON policy cannot
  expand routing. Before changing or restarting a shared route, operators run
  `ccr-fallback-policy preflight --json`; unresolved credentials, transport
  failures, and non-2xx/3xx authorization responses block the operation.
- Changed 429 backoff marking so a rate-limit response without a server
  `Retry-After` only paces the tier for one second instead of escalating
  exponentially into a 60-second cross-request skip. Server-directed
  `Retry-After` values are still honored verbatim, capped at 60 seconds.
  Coding-plan endpoints that reject some requests under concurrency while
  admitting others now stay eligible for dispatch instead of being
  blanket-skipped.
- Added failover-v2 admission control. Upstream attempts now acquire per-route
  in-flight permits with AIMD limits (`Provider.maxInflight`, default 8,
  bounds 1..64); capacity-deferred requests move behind same-sweep eligible
  tiers, and all-deferred sweeps use full jitter. Streaming slots release when
  the upstream stream completes cleanly.
- Added the global `Router.retryBudgetPercent` budget, default 20 percent with
  a floor of three retries. A zero value disables retries. Overflow is counted
  by `ccr_retry_budget_overflow_total`.
- Changed deterministic failure handling for 400 and 422 responses: they are
  now rejected after one attempt on a tier unless the body is a
  context-window rejection. Context-window errors remain retryable so the
  cascade can move to a larger-context tier. Added
  `ccr_deterministic_rejections_total`.
- Changed the enabled retry-sweep hold default from unlimited to 60 seconds;
  `maxHoldMs: 0` remains an explicit unlimited opt-in. EWMA success durations
  and failure penalties are clamped to the effective upstream timeout, and
  held-request time is now reported by `ccr_hold_wait_seconds`. Negative
  success duration bounds are ignored in favor of the measured elapsed time
  so a malformed limit cannot synthesize a zero-latency sample.
- Added optional conversation-provider stickiness under
  `Router.stickySessions`. It is disabled by default, honors the pinned route
  prefix, preserves configured order within each family, and only reorders
  the fallback portion when a remembered provider family is available.
  Integration coverage now pins this reorder: a remembered alpha conversation
  stays on alpha over a beta-first configured chain via an unpinned request.
  In the absence of conversation metadata, the hashed fallback key combines
  the system prompt with the complete first user message, and overflow evicts
  oldest entries in a loop so the local map shrinks back to its 10,000-entry
  cap.
- Added optional tail-latency hedging under `Router.hedging`. When enabled, a
  primary attempt that exceeds `ttftThresholdMs` races one next-tier attempt;
  the first usable result wins and the loser is cancelled. Hedges draw from
  the global retry budget and fallback admission permits. Hedging is disabled
  by default and exposes launch, hedge-win, and primary-win counters.
  Review fix: only a successful result wins the hedge race. When the first
  attempt completes with a transport or deterministic failure, the router now
  awaits the competing attempt before reporting, so a fast failed hedge can no
  longer cancel a healthy in-flight primary (or the reverse).
- Changed retry-budget exhaustion to stop the cascade without overriding the
  sweep's failure mix: a sweep that exhausted the budget while only seeing
  rate limits now surfaces the synthesized 429 (with `Retry-After`) instead of
  a terminal 503. Budget exhaustion no longer counts as a tier failure.
- Changed client-key activation to a dedicated `AUTH_HOST`/`AUTH_PORT` listener.
  The existing `HOST`/`PORT` listener remains unauthenticated for local
  clients, while Cloudflare or another reverse proxy targets only the separate
  authenticated listener. Configuration rejects a key without an auth port and
  rejects using the same port for both contracts.
- Added optional client-facing authentication through `CLIENT_API_KEY`. When
  configured, callers must present the same key as standard
  `Authorization: Bearer` or Anthropic-style `x-api-key`; all API, preset,
  metrics, and observability routes are gated while `/health` remains a
  content-free liveness probe. The key is stored as a constant-time digest and
  can be exposed through a path-scoped Cloudflare Tunnel without sharing
  upstream provider credentials. New remote-API documentation covers client
  base URLs and ingress rules.
- Hardened Responses-to-Anthropic continuation normalization for Codex tool
  turns: blank assistant messages are dropped, parallel tool calls are merged
  into one assistant turn, and their results are merged into the immediately
  following user turn. This prevents fallback providers from rejecting a
  sequence with `tool_use` blocks that lack adjacent `tool_result` blocks, and
  avoids feeding Codex quote-only continuation messages back as visible text.
  Streaming Responses conversion also withholds a quote-only assistant prefix until
  the turn's next item is known: tool use drops it, while completing without a
  tool call emits the text unchanged.
  Validation: regression coverage reproduces blank Codex continuations plus parallel
  tool calls/results, and `cargo clippy --all-targets -- -D warnings` plus
  `cargo test --all-features` pass locally.
- Continuation repair now handles structurally incomplete histories without
  fabricating success: a missing tool result becomes an explicit error result, an
  unmatched or duplicate result is retained as labeled text, and the next user turn
  remains protocol-valid. This is applied only after malformed continuation shape is
  detected, so complete tool histories pass through unchanged.
- Review hardening preserves pairing when OpenAI tool arguments are truncated or
  invalid by carrying the raw arguments in a typed marker, deduplicates repeated
  tool IDs, drops blank assistant fragments, moves tool results ahead of text,
  and moves continuation repair inputs instead of deep-cloning whole histories.
- Added an optional shared fallback-policy helper for multiple local listeners.
  One policy derives registered configurations while retaining their primary
  routes, protocol settings and retry hold limits. Service launchers and worker
  validation can import the same loader; file synchronization requires an idle
  listener restart before it is live. Local runtime checks cover successive
  Responses-to-Anthropic fallback and all-tier rate-limit backoff. Review fixes:
  consumer JSON files keep their original file mode across syncs and first
  writes use the umask default, symlinked consumers are written through rather
  than detached, the rename is followed by a parent-directory fsync, stale
  staging files from interrupted syncs are reported (scoped to registered
  consumer prefixes) instead of deleted so `check` stays read-only, reserved
  policy and credential filenames are rejected as consumer names, provider
  `models` must be a list for route validation, reads and writes pin UTF-8,
  `serve` resolves the binary via `CCR_TEST_BINARY`/`CARGO_HOME`/PATH, reads
  the consumer file once, preflights the credentials file before rewriting
  anything, and injects runtime credentials only for registered consumers, and
  preflight credential probes attach provider `extra_headers` alongside the
  auth header on every probe request (extra values override the auth header on
  a key collision, matching CCR dispatch) instead of sending each extra header
  as a standalone unauthenticated request, and `restart_required` is
  documented as empty under `check` because no files were
  rewritten. Follow-up review fixes: duplicate provider names in a consumer or
  the shared provider list are rejected instead of silently keeping the last
  entry, consumer names containing glob metacharacters are rejected so the
  staging-file scan stays literal, that scan follows symlinked consumers to
  their resolved target directory, `serve` resolves credential values before
  rewriting the consumer configuration and tolerates an absent
  `runtime-credentials.json` when every referenced variable is inherited, the
  credential mode check runs on the opened descriptor instead of a separate
  stat, a failed parent-directory fsync after the rename no longer aborts the
  remaining consumers, the umask is read once at import to close the
  process-global 0666 window, and a failing `fchmod` can no longer leak the
  raw staging descriptor.
- Added `Router.strictTierOrder` (default `false`): when true, the tier list
  is a strict preference chain — tiers are attempted in configured order and
  a later tier only serves when every earlier tier fails — instead of the
  EWMA latency-weighted reordering, which load-balances by measured latency
  and shuffles equal or unmeasured tiers. Direct-route requests still pin
  their tier to the front, GP reranking never reorders a strict chain (the
  GP plan is still used for observations), and combining it with `topK` is
  rejected at config load since strict mode always serves the full chain.
  Purpose-built for quality-ordered fallback chains (e.g. GLM 5.3 →
  GLM 5.3-FlashX → GLM 5.3-Flash) where a faster cheap model must not
  preempt the preferred one.
- Validation: a unit test now walks `examples/*.json`, sets placeholder
  values for every `${VAR}` reference, and loads each file through the real
  `Config::from_file` path (env expansion, credential gate, provider
  contracts, model aliases, retry sweeps), so shipped example templates can
  no longer rot silently after field renames or loader changes.
- Added `examples/config.followers.json`: a follower-oriented multi-provider
  template (GLM coding plan primary tier, MiniMax Token Plan secondary,
  NVIDIA NIM free overflow tier, retry sweeps enabled with a bounded
  hold: an 8-minute maxHoldMs kept below the 10-minute client timeout
  Claude Code and the Anthropic SDK default to, a 3-minute per-attempt
  API_TIMEOUT_MS, and maxSweeps bounded to 4). The template validates as
  shipped and uses only environment-variable credential placeholders.
- README: added a "Why route at all" section documenting the defense-in-depth
  rationale (provider-layer failure modes, held retries, client/provider
  decoupling, quota isolation, single credential path, per-tier measurement),
  and the Quickstart now points to the follower template as the recommended
  multi-provider starting point.
- Hardened retry sweeps from review round 3: the inter-sweep cooldown is
  floored at 1ms after clamping (defense in depth against a zero-cooldown
  config re-cascading back-to-back), and `ccr_retry_sweeps_total` plus the
  hold log now fire only after the cooldown completes with hold budget
  remaining, so a sweep that would land on the maxHoldMs deadline is never
  counted; `sweepCooldownMs: 0` with `retrySweeps.enabled` is now rejected
  at config load in `Config::from_file`, so `start` and every other entry
  point enforce it, not just the validate subcommand; the
  `ccr_retry_sweeps_total` counter is persisted and restored like every
  other counter.
- Hardened retry sweeps from review round 2: deterministically rejected
  tiers (401/402/403/404) are now skipped in all later sweeps instead of
  being re-attempted once per sweep in mixed cascades; sweeps that consist
  entirely of backoff-skipped tiers carry the tracker's live backoff window
  into the inter-sweep cooldown and the terminal 429's retry-after header;
  the converted raw-429 path now records the rate-limit hit and backoff
  metrics keyed identically to dispatch's classified-429 path; the maxHoldMs
  check is gated so the first cascade always runs and a sweeps-disabled
  config is unaffected, and a clamp-to-zero cooldown no longer counts or
  logs a phantom sweep; `ccr-rust validate` rejects `retrySweeps.enabled`
  with `sweepCooldownMs: 0` (unbounded hot re-cascade).
- Added opt-in router-level retry sweeps (`Router.retrySweeps`): when every
  tier in the cascade fails, the router holds the client request in flight
  and re-cascades the full tier list after a cooldown instead of immediately
  synthesizing a 429/503. Harness-level retry loops (Claude Code, Codex)
  never observe the failure and so never hit their give-up limits; they only
  see elevated latency. `maxSweeps` (0 = unlimited) bounds extra sweeps,
  `maxHoldMs` (0 = unlimited) bounds the wall-clock hold, and the inter-sweep
  cooldown stretches to the strongest Retry-After hint capped at the
  rate-limit tracker's 60s ceiling. Deterministic rejections (401/402/403/
  404) never sweep since retrying cannot change them, and raw upstream 429s
  that would normally pass through to the client are instead tracked and
  cascaded while sweeps are enabled. Sweeps are counted in the new
  `ccr_retry_sweeps_total` metric, and the terminal 503 message now reports
  actual attempt and sweep counts. Behavior is unchanged unless enabled.
- Changed rate-limit backoff state to be keyed per `provider,model` route
  instead of per provider, so 429 backoff incurred by one model can no longer
  skip sibling models on the same provider account. Streaming successes reset
  the same per-model key that 429s dirty. Prometheus hit and backoff counters
  record the same 429 events under the full `provider,model` route key (the
  metric label is still named `tier`).
- Successes no longer clear a route's rate-limit backoff when a newer 429 was
  recorded after the successful request began: each attempt snapshots the
  route's 429 generation, and only a success from the current generation
  clears backoff. Overlapping requests can no longer erase each other's
  backoff windows.
- Added fail-fast handling for deterministic upstream rejections (401, 402,
  403, 404): the tier is failed after a single attempt instead of
  sleep-retrying, because the outcome cannot change and the retry load can
  trip provider-wide rate limits that block unrelated models (observed with an
  OpenRouter free model hard-gated to agentic harnesses starving two viable
  sibling models). Added integration coverage for fail-fast and per-model
  isolation.
- Fixed 429 events being recorded twice per event (the router loop re-recorded
  what dispatch had already recorded), which doubled the consecutive-429
  counter and escalated backoff twice as fast as configured.
- Added client-facing metadata to `Router.modelAliases` and `GET /v1/models`.
  Alias values now accept an object form (`route` plus optional `display_name`
  and `description`) alongside the existing bare `"provider,model"` string,
  and `/v1/models` lists every alias key with that metadata so gateway model
  discovery (Claude Code keeps only ids matching `claude`/`anthropic`) can
  present truthful, selectable model entries instead of silently finding zero
  usable models. Alias ids colliding with listed provider model ids enrich
  the existing entry rather than duplicating it; routing behavior and the
  Codex `models` field are unchanged.
- Fixed non-streaming Anthropic Messages responses, including responses
  translated from OpenAI upstreams, being labeled `application/octet-stream`,
  which native Anthropic SDKs reject. Serialization errors retain the router
  error path. Parsed-JSON
  fallbacks now carry `application/json`, while malformed upstream bytes retain
  the byte-stream label. Added integration coverage for MiniMax adaptive
  thinking with `max_tokens`, exact signed-thinking/tool-result replay, JSON
  schema fallback, GLM `max` effort mapping, and malformed-byte handling.
  Documented that MiniMax-M3 requires adaptive thinking and unchanged signed
  blocks while GLM 5.3 accepts mapped `max` effort.
- Added optional request tracing to a loopback OpenTelemetry Collector through
  the `telemetry` build feature and `CCR_OTEL_ENDPOINT`. Redirects and proxy
  discovery are disabled. Exported spans contain route templates, bounded methods,
  response status and stream completion, with a bounded queue and timeout.
  Request bodies, headers and raw URLs are excluded. Existing Prometheus
  metrics remain independent of telemetry export.
- Fixed telemetry provider task failures to emit a configuration-safe diagnostic.
- Bounded telemetry shutdown now runs after successful and failed command
  dispatch, including status-check errors. Provider wiring is passed explicitly
  to the server instead of using a process-global enabled latch.
- Documented the intentional reqwest version boundary and exact telemetry test
  gates. Redirect-path and timing coverage was strengthened without enabling
  telemetry CI.
- Corrected the shared test SSE parser to preserve payload indentation and
  tabs; delimiter-space regressions run within the existing stream test.

- Consolidated Codex streaming integration helpers into a shared test-support
  module while retaining protocol-specific upstream fixtures and all existing
  test coverage.
- Added offline `workers list/show/events/detail` CLI commands for inspecting
  `codex-ccr-worker` artifacts without loading full transcripts. Bounded text
  and JSON summaries expose reported usage, failures, activity, receipt state,
  and final-report previews; byte cursors support incremental polling and
  targeted tool-output inspection. Incomplete/malformed traces remain visible,
  and worker completion is never presented as verified task success. Report,
  selection, and rendering behavior use direct unit coverage, with a small
  real-process CLI smoke suite instead of repeated subprocess-based assertions.
  Non-UTF-8 run paths render lossily rather than panicking during inspection.
- Fixed reasoning controls being silently dropped on Anthropic-compatible
  upstreams. Native Messages requests retain `thinking` and `output_config`;
  translated Responses/Chat requests map explicit reasoning effort to
  `output_config.effort`, including `max`. Controls survive tool-result
  normalization, which removes synthetic DeepSeek controls added by the
  tool-message intermediate. Null native effort permits explicit OpenAI effort
  to fill it; malformed explicit effort does
  not trigger a guessed OpenAI default. Added outbound HTTP regression
  coverage for streaming and non-streaming requests. Documented native
  passthrough precedence and the existing structured-output limitation when
  translating Messages to OpenAI.
- Added a configurable `MAX_REQUEST_BODY_BYTES` request limit (default
  64 MiB, hard cap 1 GiB) that bounds wire bytes, zstd-decoded bodies,
  upstream response reads, the Responses stream adapter, and a global
  extractor body limit; 413 responses name the configured limit.
- Delivered images to Anthropic-protocol providers from Responses and chat
  clients: OpenAI `image_url` blocks convert to Anthropic `image` blocks at
  the internal boundary and survive the tool round-trip instead of being
  dropped or stringified; shorthand and object URL forms are accepted and
  media types normalized for Anthropic; assistant images serialize as text
  markers instead of vanishing.
- Converted Codex V2 `agent_message` input items to assistant turns with
  user framing for role-strict upstreams, fixing agent_message-only 400s
  and restoring native multi-agent task assignment through the router.
- Hardened credentials and config loading: startup rejects provider
  credentials whose environment references failed expansion (keyed by
  recorded failures, not text scans), 401s with placeholder keys carry a
  restart hint, and environment expansion runs per value after JSON
  parsing so keys containing quotes no longer corrupt the document.
- Documented the verified Z.AI Anthropic endpoint contract (auth, content
  blocks, streaming, vision caveats, credential-safe restart runbook) and
  live MiniMax provider verification results.
- Added optional exact `Router.modelAliases` mappings to configured
  `provider,model` routes. This lets existing clients keep their model IDs
  when the router default changes. Explicit routes and `ignoreDirect` retain
  their existing behavior; invalid aliases fail configuration validation.

- Added Kimi/GLM plan-switching instructions and a two-provider example, with
  live client verification and the existing `maxtoken` transformer needed for
  Codex-to-Kimi Anthropic requests. Refreshed Kimi/Z.AI endpoint and credential
  guidance and corrected the documented preset API, precedence, and limits.
  Aligned native Claude suite cleanup with its background/subagent overrides.
  Updated the multi-tier sample and removed an undefined provider from the
  root example's default route.
- Fixed named preset URL registration for Axum 0.7, so requests to
  `/preset/NAME/v1/messages` reach the preset handler instead of returning 404.
  Added coverage against the actual CLI server for dispatch, parameter
  precedence, missing presets, and unsupported preset transports.

- Documented opt-in local Claude Code/Codex operation and agent instructions,
  including the dated live tool-loop acceptance. Added separate API-plan and
  native-login suite recipes with observed credential isolation and shared-tier
  fallback behavior. Corrected client setup guidance for credential loading,
  Codex profile formats, and verification limits.

- Removed the GitHub push/pull-request CI workflow. Formatting, Clippy, tests,
  and dependency audits remain local validation steps; tag-triggered release
  audits and builds remain enabled.

- Updated locked Rustls to 0.23.45 and WebPKI to 0.103.15 to fix
  RUSTSEC-2026-0285. Release audits now run OSV-Scanner 2.6.0 against
  the committed lockfile and expiring exception policy, so expired exceptions
  and new OSV findings block releases.

- Updated the locked `h2` transport dependency from 0.4.13 to 0.4.18 to fix
  RUSTSEC-2026-0258, which allowed peers to queue unbounded empty HTTP/2 DATA
  frames, and updated Redis from 0.24.0 to 0.24.1 to clear its Rust
  future-incompatibility warning. Added a dependency-security record for the
  remaining transitive `lru` and `paste` advisories and the planned Redis
  client migration.

- Added a Jina MCP tool (`web_search_jina`, `web_fetch_jina`) registered on the
  daemon when `JINA_API_KEY` is set, providing live web search (`s.jina.ai`)
  and URL reading (`r.jina.ai`) to dispatched agents. Every request carries
  real-time cache-bypass and privacy headers (`X-No-Cache`, `X-Ttl: 0`, `DNT`,
  `X-No-Track`) so bursty workloads do not trip cache-abuse heuristics. This
  completes the AlphaHENG-side readiness contract that expected these exact
  tool names when the key was configured.

### Added

- **Forced provider reasoning effort** — OpenAI-compatible providers may set
  `force_reasoning_effort`; CCR applies it immediately before upstream
  dispatch so caller defaults cannot weaken a provider's required reasoning
  level while all other original OpenAI request fields remain intact. Configuration
  loading rejects unsupported values and non-OpenAI provider protocols.

- **Cached-input token accounting** — `/v1/usage` now reports aggregate
  `total_cache_read_tokens` and `total_cache_creation_tokens` alongside the
  existing per-tier cache splits, persisted across restarts like the other
  totals. Pricing accepts optional `cache_read_per_million_tokens` and
  `cache_creation_per_million_tokens` rates; cost estimates bill the cached
  share at those rates when configured and at zero otherwise, so `cost_usd`
  stays an honest lower bound instead of billing cached traffic at the full
  input rate. Pre-request routing estimates still treat prompts as uncached
  because the hit rate is unknown before dispatch; cached-prefix affinity as
  a routing signal stays out until measured telemetry justifies it.
  Pseudo-streamed (`forceNonStreaming`) responses now carry
  `cache_creation_input_tokens` in `message_start` usage alongside the
  cache-read split, matching the non-streaming response body.

### Changed

- **Prompt-volume normalization for usage accounting** — recorded
  `input_tokens` now always count the full prompt volume including cache
  activity. Anthropic-protocol paths (non-streaming and streaming) add the
  separately reported `cache_read_input_tokens` and
  `cache_creation_input_tokens` back into the recorded input, and the
  Anthropic stream tracker now reads `message_start`'s `message.usage`
  (previously only top-level `usage`, which missed input and cache splits on
  providers that omit them from `message_delta`). Passthrough responses keep
  `cache_creation_input_tokens` for clients, the MiniMax transformer no
  longer folds cache tokens into `input_tokens` (usage recording sums the
  fields itself; folding would double-count), and token-drift verification
  compares the pre-request estimate against the full raw prompt volume so
  high cache-hit traffic no longer reads as false drift.

- **Responses and stream edge cases** — Normalize empty function arguments,
  preserve reasoning summaries, accept RFC 3339 response timestamps, ignore
  duplicate terminal stream events, preserve non-object `error` metadata, and
  remove stale entity headers when JSON responses are rewritten as SSE. String
  request input and reasoning summaries now also survive the complete
  Responses-client pseudo-streaming path. Reasoning remains a distinct Responses
  output item, parallel streamed tool calls retain their original indices, and
  cached/reasoning token details survive both adapter directions and cached
  input is included in operator usage metrics. Refusals remain typed Responses
  refusal blocks instead of being flattened into ordinary answer text,
  reasoning controls and continuation IDs reach Responses upstreams, incomplete
  terminal metadata survives both response modes, Anthropic callers receive
  refusal-only results as text, compressed oversize requests return HTTP 413,
  and malformed text blocks fail locally. Native
  Anthropic pseudo-streams omit unsigned reasoning summaries, Responses request
  bodies and zstd windows are bounded, oversized bodies return HTTP 413, and
  malformed empty requests fail locally. Pseudo-stream tool calls use dense
  OpenAI indices even when internal text or reasoning blocks precede them.
  Streaming regression coverage uses a deterministic upstream-tail gate rather
  than a machine-load-sensitive wall-clock race. Same-protocol Responses routes
  retain native tools and one response identity, reasoning controls are
  validated and translated symmetrically, terminal event types preserve failed
  and cancelled states, absent metadata is omitted instead of serialized as
  `null`, and unsupported request encodings return HTTP 415.
  Native Responses-to-Responses routing now also preserves file inputs, the
  complete upstream response envelope, native tool output items, citation
  annotations, and exact pseudo-stream item events. Chat structured-output
  schemas are translated to Responses `text.format`; invalid tool controls and
  malformed reasoning objects are rejected locally. Trusted native envelopes
  travel through response extensions instead of client-visible JSON bridge
  fields, so neither callers nor upstream providers can inject internal state.
  Native background Responses may remain queued or in progress with empty
  output while their complete tracking envelope is returned unchanged; chat
  adapters still reject unusable empty results. Native failed envelopes retain
  their response identity and error receipt, pseudo-streams use stable output
  indices and empty initial items before replayed deltas, queued streams retain
  their non-terminal event type, and explicit null continuation IDs are omitted.
  The native-envelope error bypass is restricted to actual Responses providers,
  so Chat-protocol HTTP-200 error bodies still trigger tier fallback. Replayed
  pseudo-stream deltas carry their preserved item IDs and output indices, and
  function-call arguments stream after an empty initial item. Ambiguous
  flattened deltas are suppressed when a native envelope has multiple matching
  items or content blocks, including summary-only reasoning, leaving exact
  added/done/completed items authoritative. Native function, custom-tool,
  computer, local-shell, shell, apply-patch, and MCP-approval continuation
  results now pass pre-routing validation and reach Responses providers intact.
  Responses stream adapters emit translated deltas before upstream EOF, parse
  each frame once within a bounded byte budget, preserve the active response
  identity on adapter failures, and preserve exhausted-tier HTTP 429 responses.
  Live OpenAI streams also retain cached and reasoning token details through
  Anthropic translation. Anthropic-native tool-use frames become Responses
  function-call events, encoded upstream streams fail explicitly instead of
  corrupting translated bytes, and Chat fallbacks omit continuation identity
  metadata from tool-result content. Native Responses requests now fail an
  incompatible transformed-provider route rather than silently dropping
  Responses-only fields. Synthesized text streams now emit the Responses
  content-part lifecycle, and every non-null embedded error keeps cascading
  instead of turning a malformed HTTP 200 into a false success, including in
  wrapped gateway envelopes. Chat image detail hints also survive Responses
  conversion.
  The optional sindexer integration is pinned to its reviewed task-aware
  embedding-prefix release on `main`.

- **Quickstart-oriented documentation** — README restructured around a
  two-minute quickstart, installation (source + Docker), usage examples, and a
  troubleshooting FAQ. New `examples/` directory with minimal and multi-tier
  configs plus a smoke-test script. CLI `--help` output now includes usage
  examples for every command, and `docs/cli.md` documents the previously
  missing `dashboard`, `mcp`, `mcp-daemon`, and `captures` commands.
- **Responses API upstream protocol** — Providers may set
  `protocol: "responses"` to send bounded non-streaming requests to
  `/responses`. CCR-Rust converts chat messages, multimodal input, tools,
  function-call history, completed text, tool calls, and usage while preserving
  the existing Anthropic and OpenAI client contracts. Responses upstreams are
  forced through the existing JSON-to-SSE wrapper when a client requests a
  stream.

- **Per-request token audit on `/v1/token-audit`** — New read-only endpoint
  exposing recent per-request telemetry (timestamp, tier, and the pre-request
  token-count breakdown: message, system, tools, total) so consumers can
  correlate individual requests with the aggregate `/v1/usage` counters.

- **Cost reporting on `/v1/usage`** — The usage summary now returns
  `total_cost_usd` and a per-tier `cost_usd`, computed at request time from the
  provider's resolved model pricing (`pricing_for_model`) as each response is
  recorded. A new `ccr_cost_usd_total` counter is tracked per tier and persisted
  and restored alongside the token counters, so cost survives restarts. Unpriced
  tiers contribute nothing, making the total a lower bound when some providers
  lack pricing.
- **Self-contained GP routing** — Vendored the Apache-2.0 `gp-routing` crate at
  its pinned upstream commit so public builds no longer require access to a
  private repository.
- **Standalone sindexer dependency** — Pin the optional MIT-licensed sindexer
  integration to its public Git commit so CCR-Rust builds no longer require a
  sibling checkout.
- **Provider and model pricing** — Added optional USD-per-million input/output
  pricing with model-specific overrides and continuous per-request cost
  features for GP routing.

- **Z.AI GLM-5.2 with reasoning_effort** — Added GLM-5.2 model with configurable
  `reasoning_effort` parameter (`low`, `medium`, `high`). The `glm` transformer now
  injects `reasoning_effort=medium` by default for GLM-5.2/5.1/5-turbo models, enabling
  control over reasoning depth while maintaining backward compatibility with legacy
  `` tag extraction.

- **MiniMax M3 with adaptive thinking** — Added MiniMax-M3 model with native Anthropic-style
  `thinking` blocks support. The `minimax` transformer now distinguishes between M3 models
  (using `thinking: {type: "adaptive"}`) and M2.x models (using `reasoning_split: true`),
  with proper handling of structured `reasoning_content` arrays from the OpenAI-compatible endpoint.

- **MiniMax highspeed variants** — Added MiniMax-M2.7-highspeed and MiniMax-M2.5-highspeed models
  for faster inference while maintaining the same performance characteristics.

- **Provider request transformations** — Both `glm` and `minimax` transformers now include
  `transform_request` methods that strip Anthropic-specific passthrough fields (`metadata`,
  `anthropic-beta`, `anthropic-version`) to ensure clean upstream requests.

- **Rust dependency security refresh** — Updated `quinn-proto`,
  `crossbeam-epoch`, `anyhow`, and `memmap2` to patched releases and added a
  SHA-pinned, fork-safe RustSec audit job so future vulnerable lockfile changes
  fail CI without granting third-party actions write access.
  Migrated the direct HTTP client to `reqwest` 0.12, removing the unmaintained
  `rustls-pemfile` dependency from the resolved graph.
  Updated the `cargo-deny` policy for the current schema, reviewed license and
  Git-source allowances, made path/Git dependency versions explicit, and made
  CI validate and use the checked-in lockfile for every dependency-sensitive
  job. CI and release tags enforce both `cargo-audit` and `cargo-deny` before
  any platform build, and release builds remain locked to that audited
  dependency graph.
- **Authenticated native MCP daemon** — `mcp-daemon` now requires a bearer token
  from `--auth-token` or `CCR_MCP_AUTH_TOKEN`, compares presented credentials in
  constant time, and protects both `/health` and `/mcp`.
- **Private configurable Pyright workspaces** — Pyright now requires
  `--pyright-workspace-dir` or `CCR_MCP_PYRIGHT_WORKSPACE_DIR` alongside the
  project root, enforces mode `0700`, and removes stale CCR-owned UUID
  workspaces at daemon startup without traversing symlink targets.
- **GP routing enabled in standard builds** — Added `gp` to the default feature
  set, expanded the encoder and default candidate limit from 8 to 32 routes,
  and reject GP-enabled configuration when using an explicitly GP-free build.
- **Uncertainty-respecting cost ordering** — Cheaper routes are promoted only
  inside the GP posterior quality credible set, avoiding an arbitrary scalar
  exchange rate between predicted quality and dollars.
- **CLI-only debug capture access** — Removed the unauthenticated capture HTTP
  routes. Private captures can now be inspected only from the local
  `ccr-rust captures` command.

- **Default coding model** — Changed default routing from `glm-5.1` to `glm-5.2` for improved
  reasoning and coding performance with configurable reasoning effort.

- **Z.AI model lineup** — Updated Z.AI models to `glm-5.2`, `glm-5.1`, `glm-5-turbo`, `glm-4.7`
  (added `glm-5.2` at the front of the tier ordering).

- **MiniMax model lineup** — Updated MiniMax models to `MiniMax-M3`, `MiniMax-M2.7`,
  `MiniMax-M2.7-highspeed`, `MiniMax-M2.5`, `MiniMax-M2.5-highspeed` (added M3 and highspeed
  variants to the tier ordering).

### Fixed

- **Responses protocol validation and streaming contracts** — Accept completed
  payloads with null error fields, preserve flat function tools, reject malformed
  images and unsupported tools, normalize wrapped Responses payloads before
  success accounting, retain tier headers during pseudo-streaming, and emit
  OpenAI usage exactly once on the terminal stream chunk.
- **OpenAI gateway envelope and lifecycle compatibility** — Non-streaming
  OpenAI-compatible responses wrapped as `{success:true,data:{...}}` are
  normalized before deserialization, and `content_block_stop` now follows the
  streaming Anthropic-to-OpenAI path. Strict OpenAI clients no longer receive
  a raw Anthropic lifecycle frame. Anthropic input/output token fields are
  mapped to OpenAI prompt/completion/total usage, and translated streams end
  with a standard choices-empty usage chunk.

- **Streamed SSE usage matches recorded usage** — In the OpenAI→Anthropic
  translated streaming path, the prompt-token fallback to the pre-request
  estimate is now applied before the final `message_delta`/stop events are
  serialized. Previously clients could see `input_tokens: 0` in the final SSE
  usage while `/v1/usage` and cost accounting counted the estimated prompt,
  leaving per-response and aggregate accounting inconsistent.

- **No synthetic zero-drift samples** — Token-drift verification on both
  streaming paths now receives the raw upstream input-token value instead of
  the estimate-substituted one. Streams whose providers omit usage are skipped
  by drift verification (nothing to compare) rather than recorded as false
  0%-drift samples that diluted `/v1/token-drift` statistics.

- **Private bounded debug capture** — Raw provider capture remains explicitly
  disabled when configuration is absent, defaults to error-only capture when
  enabled, enforces `0700` directories and `0600` files on Unix, creates files
  without overwriting existing paths, and applies retention after every write
  only to current CCR-owned files. Zero or excessive retention limits are now
  converted to bounded values without deleting legacy captures or unrelated
  files. Body limits are clamped to 2 MiB without splitting UTF-8; optional
  headers are bounded and redact common credential names; HTTP failures, rate
  limits, and provider errors embedded in success responses retain failure
  semantics. Listing and statistics ignore symlinks and legacy files and are
  capped at 100 captures, 4 MiB per file, and 16 MiB per pass.

- **GP configuration validation** — Reject invalid KPLS dimensions during
  startup validation and before fitting so bad configuration cannot trigger
  repeated failed refits, and cap public backend-ranking inputs to the fixed
  32-slot feature capacity.

- **MiniMax structured reasoning handling** — The `minimax` transformer now correctly extracts
  and normalizes reasoning content from MiniMax-M3's structured `reasoning_content` array
  format (returned by the OpenAI-compatible endpoint) into plain text for consistent handling.

- **GLM reasoning_content preservation** — The `glm` transformer now preserves modern Z.AI
  responses that already include `reasoning_content` in the OpenAI format, merging legacy
  `` tag extractions with modern API responses when both are present.

- **LongCat Thinking response normalization** — Added a `longcat-thinking`
  transformer and changed native Anthropic response dispatch to apply response
  transformers before strict deserialization. This lets CCR-Rust normalize
  LongCat's unsigned `thinking` blocks before OpenAI-compatible clients require
  a `choices[]` response shape.
- **Anthropic Bearer auth provider option** — Added provider-level
  `auth_header = "authorization"` support so Anthropic-compatible upstreams
  that require `Authorization: Bearer` can route through the native Anthropic
  dispatch path without a custom transformer.
- **Centralized Pyright type-checking via MCP daemon** — New `type_check` native tool runs
  Pyright on the hub, eliminating per-worker Pyright/Pylance instances. Workers send file paths
  and optional content overlays; the hub creates ephemeral workspaces, runs `pyright --outputjson`,
  and returns structured diagnostics. Bounded to 3 concurrent invocations via semaphore.
- **`--host` flag for MCP daemon** — Daemon now accepts an explicit bind address while
  keeping the default on `127.0.0.1`; set `--host 0.0.0.0` or `CCR_MCP_DAEMON_HOST`
  to opt into worker access from other machines.
- **`--pyright-root` flag for MCP daemon** — Sets the project root for Pyright workspace
  preparation. Gated: tool only registers when the flag or `PYRIGHT_PROJECT_ROOT` env var is set.

- **Security dependency refresh** — Pinned `openssl` to `0.10.80`, `rand`
  to `0.8.6`, and upgraded `ratatui` to `0.30.0` so the router lockfile can
  resolve away from the current Dependabot advisories affecting `openssl`,
  `rand`, and transitive `lru` usage, including the follow-up AES-KW-PAD
  `CipherCtxRef::cipher_update_inplace` advisory.

- **Codex Responses token limit routing** — `/v1/responses` requests now map
  `max_output_tokens` to OpenAI chat-compatible `max_completion_tokens` instead
  of legacy `max_tokens`, matching newer OpenAI reasoning model requirements.

## [1.3.0] - 2026-04-09

### Changed

- **BREAKING: 429 pass-through instead of internal tier cascade (superseded after release)**
  When a provider returned HTTP 429 (rate limited), this release passed the response
  through to the client with a normalized error body
  (`type: "rate_limit_error"`, `code: "rate_limited"`) and upstream headers intact,
  plus an `x-ccr-tier` header identifying which tier was rate-limited, instead of
  cascading to the next tier internally. This pass-through was reverted one day after
  release (2026-04-10): dispatch classifies 429s as tracked failures again and the
  cascade with terminal 429 synthesis is restored. See `[Unreleased]` for the live
  behavior; do not rely on this entry to describe current code.

- **`honor_ratelimit_headers` default changed to `true`** — Per-provider setting now defaults
  to `true`, meaning ccr-rust proactively skips tiers that report `X-RateLimit-Remaining: 0`
  on successful responses. Set to `false` for providers (like Z.AI) that send informational
  rate-limit headers without actually enforcing them.

- **All-tiers-exhausted response collapsed to 503 (superseded after release)** — In this
  release, the non-streaming "all tiers exhausted" path stopped distinguishing rate-limit
  exhaustion and always returned HTTP 503 with `server_error` type, because 429s were
  passed through at the dispatch layer. That distinction was restored together with the
  cascade revert: rate-limit exhaustion now produces a terminal 429 response
  (`rate_limit_exhausted_response`), and HTTP 503 is reserved for non-rate-limit
  failures. See `[Unreleased]`.

## [1.2.0] - 2026-04-07

### Added

- **Benchmark harness** — Added `criterion` benchmarks (`benches/concurrent_streams.rs`)
- **Crate metadata** — `description`, `repository`, `keywords`, and `categories` in Cargo.toml

### Fixed

- **Pseudo-SSE tool_use and thinking blocks dropped** — `emit_anthropic_sse_events()` in
  `streaming.rs` only handled `Text` content blocks, silently skipping `ToolUse` and `Thinking`
  via `_ => continue`. When `forceNonStreaming: true` is enabled, all non-streaming Anthropic
  responses pass through this function. Any response containing tool calls was converted to SSE
  with `stop_reason: tool_use` but no actual tool_use content blocks, causing Claude CLI to fail
  with `[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=tool_use` (exit code 1).
  Now handles all three `AnthropicContentBlock` variants: `Text` (text_delta), `ToolUse`
  (content_block_start with metadata + input_json_delta), and `Thinking` (thinking_delta +
  signature_delta). Added 3 unit tests.

### Changed

- **Open source cleanup** — Removed internal framework references from documentation and source.
  Added SPDX license headers to all source files.

## [1.1.1] - 2025-02-14

### Added

- **Gemini Integration** — Direct API access to Google Gemini models for context compression
  - New `gemini` provider with OpenAI-compatible endpoint
  - `gemini-3-flash-preview` model support (1M+ token context window)
  - Documentation preset for cost-effective context compression
  - Comprehensive [Gemini Integration Guide](docs/gemini-integration.md)

- **Environment Variable Expansion** — Use `${VAR_NAME}` syntax in config files
  - Automatic `.env` file loading from working directory and `~/.claude-code-router/`
  - Secure API key management without hardcoding

### Changed

- **Removed `longContext` / `longContextThreshold`** — Vestigial feature replaced by explicit presets
  - Use the `documentation` preset for context compression instead
  - Cleaner configuration with explicit routing control

- **Updated Documentation**
  - README.md: Added Gemini to supported providers
  - configuration.md: Added environment variable section, removed longContext
  - presets.md: Added built-in presets documentation

### Cost Savings

With Gemini Flash for context compression:

| Scenario          | Before | After  | Savings   |
| ----------------- | ------ | ------ | --------- |
| 200K → 20K tokens | $0.60  | $0.075 | **87.5%** |

At 1000 requests/day, this saves **$500+/day**.

## [1.1.0] - 2025-02-11

### Added

- **MiniMax M2.5 Support** — Updated to latest MiniMax models
- **Enhanced Transformer Chain** — Improved reasoning extraction for DeepSeek and MiniMax
- **Dashboard Persistence** — Optional Redis-backed metrics storage

### Changed

- **Simplified Configuration** — Removed deprecated fields
- **Improved Error Handling** — Better error messages for configuration issues
- **Documentation Updates** — Clarified preset routing and tier management

## [1.0.0] - 2025-02-01

### Added

- Initial release
- Multi-provider routing with automatic failover
- OpenAI and Anthropic wire format support
- SSE streaming support
- TUI dashboard for monitoring
- Preset-based routing
- Token drift monitoring
- Prometheus metrics
