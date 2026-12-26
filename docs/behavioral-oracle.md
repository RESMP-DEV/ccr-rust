# CCR-Rust Behavioral Oracle

This document states the externally observable behavior contracts CCR-Rust
guarantees, each with a concrete mechanism and a verified source location, a
positive assertion a client or operator can observe, and a negative control
that distinguishes the behavior from a nearby wrong implementation. Every
`path:line` citation was checked against the worktree at commit
`5e574be102f3517705ed4582f981e8b52a5efac1`.

Scope note: an invariant is a claim about the live code path, not a claim that
a mock upstream exercised it in CI. Where the source deliberately narrows the
guarantee (for example, provider-entry unknown keys), the invariant states the
narrower behavior rather than an aspirational one.

## Domain 1: Terminal HTTP status and exhaustion (`ORACLE-ROUTE`)

### ORACLE-ROUTE-01: Plugin rejection is terminal HTTP 500

- **Mechanism:** `TryRequestError::PluginRejected` is a distinct variant
  (`src/router/types.rs:38`). The dispatch arm returns immediately without
  retrying the tier and without cascading (`src/router/mod.rs:1086`,
  `src/router/mod.rs:1109-1113`). The response body is
  `{"error":{"type":"api_error","message":"request rejected by fail-mode plugin
  '<name>'","code":"transform_rejected"}}` with status 500
  (`src/router/terminal.rs:55-82`).
- **Positive assertion:** a request whose `on_error: "fail"` plugin rejects
  the payload receives exactly one HTTP 500 whose `error.code` is
  `transform_rejected`, and `x-ccr-served-route` names the tier that ran the
  plugin (`src/router/terminal.rs:76-80`).
- **Negative control:** the client body never contains the plugin's stderr or
  the rejected payload; the server log keeps the detail
  (`src/router/terminal.rs:63-68`). A 500 that is the result of a retry loop
  or that reached a second tier would violate the invariant.

### ORACLE-ROUTE-02: All-candidates-rate-limited returns 429 with Retry-After

- **Mechanism:** after all sweeps, `(saw_rate_limit || saw_admission_deferral)
  && !saw_non_rate_limit_failure` selects the 429 path
  (`src/router/mod.rs:1235`). `Retry-After` is at least 1000 ms, either the
  maximum upstream hint or the sweep-cooldown floor
  (`src/router/mod.rs:1237-1243`). The response carries `x-ccr-tier`,
  `x-ccr-rate-limited-tiers`, `x-ccr-deferred-tiers`,
  `x-ccr-exhausted-tiers`, and `x-ccr-served-route`
  (`src/router/terminal.rs:99-180`).
- **Positive assertion:** with every tier 429-backed-off or
  admission-deferred, the terminal status is 429, `Retry-After >= 1`, and the
  union header is present even when one of the two reason-specific headers is
  omitted for an empty list (`src/router/terminal.rs:150-176`).
- **Negative control:** a mixed failure (one tier 500, another tier 429) must
  not return 429; it returns 503 with the same `details` array attached
  (`src/router/terminal.rs:193-219`). An empty
  `x-ccr-rate-limited-tiers` header is never emitted
  (`src/router/terminal.rs:162-166`).

### ORACLE-ROUTE-03: Pre-skipped backed-off tiers feed the terminal 429

- **Mechanism:** the sweep skips tiers whose backoff is still active and
  records `saw_rate_limit = true`, a rate-limited route entry, and the live
  remaining backoff as the `Retry-After` hint
  (`src/router/mod.rs:720-760`, specifically `:721-741`).
- **Positive assertion:** when all tiers are still in backoff, the client gets
  a 429 without any upstream attempt, and `Retry-After` reflects the real
  remaining backoff rather than a fixed floor.
- **Negative control:** a tier skipped for a non-rate-limit reason (circuit
  open, auth/missing endpoint) does not set `saw_rate_limit`
  (`src/router/mod.rs:752-760`), so it cannot manufacture a 429.

### ORACLE-ROUTE-04: Deterministic 4xx rejection stops retries and is memoized

- **Mechanism:** `provider_upstream_error` maps 400/401-404/422 (except
  context-window rejections) to `TryRequestError::Rejected`
  (`src/router/dispatch.rs:644-648`). The dispatch arm records the tier in
  `rejected_tiers` and breaks out of the retry loop
  (`src/router/mod.rs:1067-1081`). Later sweeps skip memoized rejected tiers
  (`src/router/mod.rs:695-698`, `src/router/mod.rs:782`).
- **Positive assertion:** one deterministic 401 produces one upstream attempt
  for that tier per request, then the tier is skipped for the rest of the
  cascade, and a 401/402/404 is classified as `EndpointAuthOrMissing`
  (`src/router/dispatch.rs:669-673`).
- **Negative control:** a context-window rejection is deliberately not
  memoized as a deterministic failure, so a later larger-context tier can
  still serve it (`src/router/dispatch.rs:644-648`).

### ORACLE-ROUTE-05: Exhausted non-rate-limit failures return 503

- **Mechanism:** after the 429 branch, the coordinator calls
  `service_unavailable_response`, which sets 503 and attaches the
  rate-limit `details` only when non-empty (`src/router/terminal.rs:193-219`,
  `src/router/mod.rs:1277-1290`). A strict-model failure keeps the same 503
  status but uses `strict_model_unavailable` (`src/router/mod.rs:1265-1275`).
- **Positive assertion:** all tiers failing with 5xx/timeouts yields 503 with
  the attempt/sweep summary and any rate-limit breakdown in `details`.
- **Negative control:** a request that was only rate limited never reaches this
  branch, because `saw_non_rate_limit_failure` stays false
  (`src/router/mod.rs:1235`).

## Domain 2: Pinned prefix and learned reranking (`ORACLE-ORDER`)

### ORACLE-ORDER-01: Direct and strict pins are never reordered

- **Mechanism:** `candidate_order_at_utc_datetime` moves an explicit
  `provider,model` request to slot 0 and sets `pinned_prefix_len >= 1`; a
  strict-model request becomes a single-candidate chain with
  `pinned_prefix_len = 1` (`src/router/selection.rs:516-645`). Tier gates
  preserve surviving pinned entries by index
  (`src/router/selection.rs:600-645`).
- **Positive assertion:** a `provider,model` request always attempts that
  route first, and a strict model attempts only that route.
- **Negative control:** `ignoreDirect=true` logs and ignores the direct pin,
  so the pin does not move under that explicit operator setting
  (`src/router/selection.rs:585-591`).

### ORACLE-ORDER-02: Strict tier order is a preference chain, not a reranked list

- **Mechanism:** when `Router.strictTierOrder` is true, candidates are emitted
  in configured order instead of EWMA order
  (`src/router/selection.rs:516-535`). Even when a GP plan exists, the
  coordinator adopts its observations but does not apply its ordering to a
  strict chain (`src/router/mod.rs:482-489`).
- **Positive assertion:** with `strictTierOrder`, tier attempt order equals
  the configured tier list order.
- **Negative control:** without `strictTierOrder`, EWMA sorting and the GP
  plan may reorder the tail; the pinned prefix is still preserved.

### ORACLE-ORDER-03: Pinned prefix length is clamped and honored by every reorderer

- **Mechanism:** `plan_rerank_features` computes
  `prefix_len = pinned_prefix_len.min(ordered.len())` and only reranks
  positions at or after `prefix_len` (`src/gp_router.rs:152-159`).
  `apply_dynamic_order` splits at
  `pinned_prefix_len.min(entries.len())` and sorts only the tail
  (`src/router/dynamic_order.rs:321-355`). `stable_partition` likewise only
  sorts the suffix (`src/stickiness.rs:128-145`).
- **Positive assertion:** no learned, dynamic, or sticky reorder changes
  positions `0..pinned_prefix_len`.
- **Negative control:** the dynamic pinned-prefix relaxation applies only to a
  friendly alias resolving to the default tier, never to an explicit
  `provider,model` pin (`src/router/selection.rs:436-455`).

### ORACLE-ORDER-04: Learned reranking is capacity-bounded

- **Mechanism:** only the first `BACKEND_SLOTS` (32) configured tiers receive
  a GP feature index (`src/gp_router.rs:3`, `src/gp_router.rs:95-120`); a
  longer tier list logs that tail tiers stay in fallback order. Candidate
  reranking is additionally capped by `maxCandidates.min(BACKEND_SLOTS)`
  (`src/gp_router.rs:159`).
- **Positive assertion:** the router remains functional with more than 32
  tiers, and tail tiers are never assigned an index.
- **Negative control:** an unfitted surrogate returns the incoming order
  unchanged, so a cold process does not reorder
  (`src/gp_router.rs:143-150`).

### ORACLE-ORDER-05: Sticky sessions partition only the fallback tail

- **Mechanism:** with stickiness enabled and no dynamic ordering, the
  coordinator calls `stable_partition`, which sorts only after
  `pinned_prefix_len` and ranks the preferred provider's family first
  (`src/router/mod.rs:492-504`, `src/stickiness.rs:128-145`).
- **Positive assertion:** a conversation keeps its preferred provider first
  within the fallback portion while direct pins stay at slot 0.
- **Negative control:** an empty conversation key or an unknown preference
  returns without mutating the order (`src/stickiness.rs:134-137`).

---

## Domain 3: Rate-Limit Backoff & `Retry-After` Bounds

### ORACLE-RL-01: Starvation threshold gates local 429 backoff escalation

- **Mechanism:** `STARVATION_THRESHOLD` is `20s` (`src/ratelimit.rs:11`).
  Only a route whose most recent success is older than 20s (or that has never
  succeeded) escalates its local 429 backoff under repeated rejections
  (`src/ratelimit.rs:120-135`).
- **Positive assertion:** a route admitting concurrent successes every few
  seconds does not spiral into prolonged local lockout on isolated 429s.
- **Negative control:** a route with no admission for at least 20s escalates
  backoff on successive 429s up to `MAX_LOCAL_BACKOFF`.

### ORACLE-RL-02: Local and server-directed backoff are capped at 60 seconds

- **Mechanism:** `MAX_LOCAL_BACKOFF` is `60s` (`src/ratelimit.rs:15`).
  Server-directed `Retry-After` durations are honored verbatim up to
  `MAX_LOCAL_BACKOFF` via `retry_after.min(MAX_LOCAL_BACKOFF)`
  (`src/ratelimit.rs:137-146`).
- **Positive assertion:** a 429 carrying `Retry-After: 120` cools the route
  for 60s, not 120s.
- **Negative control:** a 429 carrying `Retry-After: 5` cools the route for
  5s rather than inflating to the 60s ceiling.

### ORACLE-RL-03: Per-route keying isolates sibling models on the same provider

- **Mechanism:** rate-limit tracker state is keyed by the full `provider,model`
  route string (`src/ratelimit.rs:112-120`, `src/router/mod.rs:720-725`), so
  `should_skip_tier(tier.as_str(), ...)` skips only the rate-limited model.
- **Positive assertion:** a 429 on `provider,model-a` never skips
  `provider,model-b` on the same provider.
- **Negative control:** a subsequent request eligible for `provider,model-a`
  alone observes the active backoff window and records `rate_limited` in the
  terminal 429 `details` array.

### ORACLE-RL-04: Generation guard prevents stale successes from clearing newer 429s

- **Mechanism:** callers snapshot `tracker.generation(tier)` before issuing
  an upstream attempt (`src/ratelimit.rs:112-117`); `record_429` increments
  `state.generation` (`src/ratelimit.rs:135`); and
  `record_success_if_current(tier, seen_generation, ...)` clears backoff only
  when `state.generation == seen_generation` (`src/ratelimit.rs:171-185`).
- **Positive assertion:** an in-flight request that started before a 429
  cannot erase the newer backoff when it finishes cleanly.
- **Negative control:** quota metadata is still updated even when the stale
  success does not clear backoff (`src/ratelimit.rs:169-185`).

---

## Domain 4: Streaming vs Non-Streaming Protocol Parity

### ORACLE-STREAM-01: Clean terminal stream completion clears backoff under the generation guard

- **Mechanism:** both the Anthropic passthrough stream pump
  (`src/router/streaming/anthropic/mod.rs:303`) and the translated OpenAI
  stream pump (`src/router/streaming/openai_translated/mod.rs:406-410`) call
  `record_success_if_current` only on clean terminal completion.
- **Positive assertion:** a complete streamed response clears an older
  backoff for the matching generation and records permit success.
- **Negative control:** a malformed `message_stop` payload does not count as
  a clean completion and leaves route backoff active (verified by
  `malformed_message_stop_does_not_clear_route_backoff` in
  `src/router/streaming/tests/anthropic.rs:319-338`).

### ORACLE-STREAM-02: Pre-stream non-200 responses preserve status, body, and headers

- **Mechanism:** stream adapters do not mask upstream pre-stream HTTP errors
  behind HTTP 200 SSE envelopes (tested in
  `src/router/responses_api/request_edge_tests.rs:120-160`).
- **Positive assertion:** a pre-stream 503 or other non-200 status reaches
  the caller with its original status code, body, and headers.
- **Negative control:** mid-stream upstream error chunks emit structured error
  frames via `emit_upstream_error_frame`
  (`src/router/responses_api/incremental_stream.rs:275`).

### ORACLE-STREAM-03: Malformed reasoning metadata is ignored without panicking

- **Mechanism:** encrypted reasoning extraction validates payload shape
  before treating values as replay signatures (tested by
  `malformed_encrypted_reasoning_array_is_not_used_as_signature` in
  `src/router/responses_api/reasoning_tests.rs:86`).
- **Positive assertion:** valid signed reasoning blocks remain replayable in
  streaming output
  (`src/router/responses_api/incremental_stream/tests.rs:24`).
- **Negative control:** a malformed reasoning array is not emitted as a
  signature.

---

## Domain 5: Request & Response Translation

### ORACLE-TRANS-01: Header-based frontend detection takes precedence over body shape

- **Mechanism:** `detect_frontend` (`src/frontend/detection.rs:27-55`) checks
  `anthropic-*` headers and `codex` user-agent substrings before falling back
  to body heuristics (`has_anthropic_format` vs `has_openai_format`).
- **Positive assertion:** a request carrying `anthropic-*` headers without a
  Codex `User-Agent` is classified as `FrontendType::ClaudeCode`; a request
  carrying a Codex `User-Agent` is classified as `FrontendType::Codex`.
- **Negative control:** when no header signal is present and the body
  matches both Anthropic and OpenAI shapes (both have `messages` with
  `role`), detection resolves deterministically to `FrontendType::Codex`
  (`src/frontend/detection.rs:45-49`).

### ORACLE-TRANS-02: Tool calls and tool results round-trip with stable block types

- **Mechanism:** Anthropic frontend preserves `tool_use` and `tool_result`
  blocks with `tool_use_id` (`src/frontend/claude_code.rs:191-235`); Codex
  frontend converts OpenAI `tool_calls` into `tool_use` blocks via
  `convert_openai_tool_call_to_tool_use` (`src/frontend/codex.rs:36-56`,
  `src/frontend/codex.rs:113-114`, `src/frontend/codex.rs:212`) and maps
  `stop_reason: "tool_use"` back to `"tool_calls"`
  (`src/frontend/codex.rs:417`).
- **Positive assertion:** assistant `tool_calls` and following `tool_result`
  entries preserve their block structure and tool call identifiers across
  translation.
- **Negative control:** invalid or non-convertible `tool_call` payloads are
  skipped by `convert_openai_tool_call_to_tool_use` returning `None` rather
  than fabricating phantom tool blocks.

### ORACLE-TRANS-03: Top-level `system` field is preserved without duplicating into `messages`

- **Mechanism:** the Anthropic parser extracts top-level `system` into
  `request.system` (`src/frontend/claude_code.rs:81-82`,
  `src/frontend/claude_code.rs:152`) and recognizes `anthropic_version` or
  `system` as Anthropic-format signals
  (`src/frontend/claude_code.rs:51`).
- **Positive assertion:** requests with top-level `system` retain the exact
  value on the normalized request struct.
- **Negative control:** requests without `system` omit the field when
  serialized (`src/frontend/mod.rs:336-349`).

---

## Domain 6: Transformer Registry & Execution Order

### ORACLE-XFORM-01: Response transforms run in exact reverse order of request transforms

- **Mechanism:** `TransformerRegistry` reverses the active transformer list
  on response execution via `.rev()` in all response-chain runners
  (`src/transformer/mod.rs:372`, `src/transformer/mod.rs:388`,
  `src/transformer/mod.rs:428`, `src/transformer/mod.rs:479`).
- **Positive assertion:** if a request runs `[A, B]`, its response runs
  `[B, A]`.
- **Negative control:** a failing `on_error: "fail"` transform aborts the
  request immediately with HTTP 500 `transform_rejected` rather than running
  remaining transforms or cascading (`src/router/mod.rs:1086-1112`).

### ORACLE-XFORM-02: Option-only built-ins are instantiated exclusively through `create_with_options`

- **Mechanism:** `OPTION_ONLY_BUILTINS` is `["maxtoken"]`
  (`src/transformer/mod.rs:691`). `create_with_options_checked` validates
  options and `create_with_options` wraps it
  (`src/transformer/mod.rs:794-841`), while reserved-name inspection still
  includes `OPTION_ONLY_BUILTINS` (`src/transformer/mod.rs:766-771`).
- **Positive assertion:** `maxtoken` with valid options constructs a working
  transformer instance.
- **Negative control:** `maxtoken` with omitted options defaults to `65536`
  (`src/transformer/builtin.rs:381`), while invalid options are rejected by
  `create_with_options_checked` (`src/transformer/tests.rs:120-126`,
  `src/transformer/tests.rs:322-345`).

---

## Domain 7: Fail-Closed Config Validation

### ORACLE-CFG-01: Unknown keys fail closed at strictly-validated config layers

- **Mechanism:** `validate_parsed_config` runs `validate_unknown_keys`
  (`src/config/validate.rs:28-85`), capturing leftover keys via serde
  `unknown_fields` maps (not `deny_unknown_fields`) and rejecting them with
  dotted paths (`unknown configuration key '{path}.{key}'`). Documentation
  keys prefixed with `_comment`, `_doc`, or `_readme` and the legacy
  top-level `Frontend` key are explicitly exempted.
- **Positive assertion:** typos at `ConfigFile`, `Router`,
  `Router.quotaSources.*`, `Router.stickySessions`, `Router.retrySweeps`, or
  `Router.tierGates.*` fail startup, `ccr-rust validate`, and `/admin/reload`.
- **Negative control (known coverage gap):** provider-layer unknown keys
  under `Providers[i]` and `api_base_url` syntax validation are not currently
  rejected by `validate_unknown_keys` or `validate_provider_contracts` at
  load time; operators must verify provider configs with `ccr-rust doctor`.

### ORACLE-CFG-02: Numeric routing and pricing bounds reject non-finite and invalid values

- **Mechanism:** `require_finite_positive` (`value.is_finite() && value > 0.0`)
  and `require_finite_non_negative` (`value.is_finite() && value >= 0.0`)
  reject NaN, infinity, and out-of-range values with full dotted paths
  (`src/config/validate.rs:133-145`). Route strings must match
  `provider,model` with non-empty halves (`src/config/validate.rs:149-158`).
- **Positive assertion:** finite positive/non-negative configured values pass
  validation.
- **Negative control:** NaN, negative, or malformed `provider,model` values
  fail validation with the exact offending field path.

### ORACLE-CFG-03: Unexpanded credential placeholders and unpaired auth listeners fail closed

- **Mechanism:** `validate_parsed_config` rejects unexpanded `${VAR}`
  credential references in provider keys, `CLIENT_API_KEY`, and
  `Router.quotaSources` (`src/config/validate.rs:346-488`,
  `src/config/validate.rs:534-545`), and enforces
  `file.client_api_key.is_some() == file.auth_port.is_some()`
  (`src/config/validate.rs:448`).
- **Positive assertion:** resolved secrets and paired
  `CLIENT_API_KEY` + `AUTH_PORT` pass load and boot checks
  (`src/main.rs:498`, `src/main.rs:602-605`).
- **Negative control:** leaving `${CCR_CLIENT_API_KEY}` unexpanded or
  setting only one of `CLIENT_API_KEY` / `AUTH_PORT` is rejected
  (`src/config/mod.rs:1206-1245`).

---

## Domain 8: Metrics & Persistence Symmetry

### ORACLE-METRICS-01: Observability HTTP endpoints expose usage, throughput, and Prometheus metrics

- **Mechanism:** the router mounts `/v1/usage` (`usage_handler`),
  `/v1/throughput` (`throughput_handler`), and Prometheus metrics
  (`metrics_handler`) (`src/main.rs:638-645`,
  `src/metrics/handlers.rs:148`, `src/metrics/handlers.rs:606`,
  `src/metrics/handlers.rs:702`).
- **Positive assertion:** each handler returns structured data sourced from
  the shared in-memory trackers (`EwmaTracker`, token/tool telemetry).
- **Negative control:** when `CLIENT_API_KEY` is configured, status checks
  against authenticated observability endpoints fail without credentials
  unless `--liveness-only` is passed (`src/main.rs:920-955`).

### ORACLE-METRICS-02: Redis persistence target resolution fails loudly when unconfigured

- **Mechanism:** `init_persistence` and `clear_redis_persistence` live in
  `src/metrics/persistence.rs:117-160`. CLI `clear-stats` resolves the URL
  from `--redis-url`, `Persistence.redis_url`, or `CCR_REDIS_URL` and errors
  when none is set (`src/main.rs:299-331`).
- **Positive assertion:** valid Redis URL + prefix initializes persistence
  and clears matching keys symmetrically.
- **Negative control:** omitting all Redis URL sources returns an explicit
  error instead of succeeding as a silent no-op.

---

## Domain 9: CLI, MCP & Worker Inspection + Graceful Shutdown Drain

### ORACLE-CLI-01: `workers` subcommands enforce bounded limits, byte cursors, and record caps

- **Mechanism:** `ccr-rust workers` exposes `list`, `show`, `events`, and
  `detail` (`src/workers/mod.rs:29-70`). Limits and character caps are
  validated by `bounded_number` (rejects `0` and values above the command
  maximum, `src/workers/mod.rs:67-70`). Event stream records are capped at
  `MAX_RECORD_BYTES = 4 * 1024 * 1024` (4 MiB, `src/workers/stream.rs:9`).
- **Positive assertion:** `events` returns `next_cursor` for stable paging
  with `--after`, and `detail` addresses one exact event by its byte cursor.
- **Negative control:** invalid cursors (beyond file length or negative) and
  zero/oversized limits are rejected loudly (tested in
  `src/workers/stream_tests.rs:216-237`).

### ORACLE-CLI-02: `status` distinguishes authenticated observability checks from `--liveness-only`

- **Mechanism:** `ccr-rust status` accepts `--client-api-key`
  (`CCR_CLIENT_API_KEY`) and `--liveness-only` (`src/main.rs:114-117`,
  `src/main.rs:920-955`).
- **Positive assertion:** `--liveness-only` checks `/health` without a
  client API key.
- **Negative control:** authenticated status checks without a key fail with
  actionable guidance naming `CCR_CLIENT_API_KEY`, `--client-api-key`, and
  `--liveness-only` (`src/main.rs:955`).

### ORACLE-CLI-03: `mcp` compression levels accept documented aliases consistently

- **Mechanism:** `ccr-rust mcp` accepts `--level` (default `"low"`),
  repeatable `--wrap <backend>`, `--include`, and `--exclude`
  (`src/main.rs:197-205`). `ToolCatalog::compress` maps aliases (`none`,
  `low`, `medium`/`light`, `minimal`/`min`/`high`/`aggressive`) in
  `src/mcp/catalog.rs:31-56` (tested in
  `tests/oracle_parity_and_boundaries.rs:1624-1657`).
- **Positive assertion:** documented level aliases compress the tool catalog
  deterministically without dropping supported entries.
- **Negative control:** `mcp-daemon` refuses unauthenticated startup when
  `--auth-token` / `CCR_MCP_AUTH_TOKEN` is absent (`src/main.rs:220-225`).

### ORACLE-CLI-04: Shutdown drains SIGHUP and reload coordinator within bounded timeout

- **Mechanism:** on `SIGINT`/`SIGTERM`, the server logs the configured drain
  timeout (`src/main.rs:1168`) and bounds SIGHUP handler and reload
  coordinator shutdown with `shutdown_timeout.clamp(1, 5)` seconds
  (`src/main.rs:560-577`).
- **Positive assertion:** clean shutdown waits for in-flight reload tasks
  before exiting.
- **Negative control:** a wedged SIGHUP or reload task times out after the
  clamped drain window, logs the timeout, and exits rather than hanging
  indefinitely.
