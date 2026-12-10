# External LLM Router Code Audit & `ccr-rust` Hardening Plan (2026-12-09)

Comparative primary-source audit of `ccr-rust` (`71c642d`) against four open-source LLM routers cloned into `/Users/kearm/Archives/upstream/` (shallow fetch-only checkouts; `bifrost @ d31207f` is treeless-cloned only because GitHub pack transfer throttled to 5 KB/s on its blob checkout):

| Repo | Language | Pinned HEAD | Audited Scope |
| --- | --- | --- | --- |
| `RESMP-DEV/ccr-rust` | Rust | `71c642d` | `src/` full static audit |
| `tensorzero/tensorzero` | Rust | `62eb8f6` | `crates/{gateway,reqwest-sse-stream,tensorzero-inference-types,tensorzero-core}` |
| `theagentrouter/agent-router` | Go | `fe8c06f` | `internal/{translator,extproc,filterapi,metrics,ratelimit,apischema}` |
| `BerriAI/litellm` | Python | `2eb1421` | `litellm/{router.py,router_strategy,router_utils,responses,llms/{anthropic,gemini}/chat}` |
| `Portkey-AI/gateway` | TypeScript | `669825c` | `src/{handlers,services,types,providers/{openai,anthropic,google}}` |

All claims below cite inspected source files and line numbers; no upstream files were edited and no runtime benchmarks were executed during this audit.

---

## 1. Confirmed Structural Flaws in `ccr-rust` (`71c642d`)

1. **Stream lifecycle & gauge skew (root cause of the live `:3457` discrepancy):**
   - `ActiveRequestGuard` (`src/router/mod.rs:530, 95-99`) drops synchronously when `handle_messages_inner` returns an SSE `Response` (`mod.rs:999, 1006`) before the first chunk reaches the client. That zeroes `ccr_active_requests` mid-stream AND drops `RetryBudget::active_requests()` (`src/retry_budget.rs:87, 113`) to `0` (floor `3`).
   - Translated `/v1/chat/completions` and `/v1/responses` streams chain 4 `tokio::spawn` tasks over `mpsc` channels (`openai_translated.rs:97` / `anthropic.rs:35` -> `tool_telemetry.rs:350` -> `openai_compat.rs:438` -> `responses_api.rs:1207`), and **two** of those tasks instantiate `ActiveStreamGuard::new()` (`openai_translated.rs:97` or `anthropic.rs:35` AND `openai_compat.rs:438`). One live stream deterministically counts as `ccr_active_streams == 2`.
   - `AppState.active_streams: Arc<AtomicUsize>` (`src/router/types.rs:81`, `src/main.rs:508`) is never updated; `gp_router` always reads `0` (`src/router/mod.rs:594`).
2. **No cross-request failure cooldown / circuit breaker for non-429 outages:**
   - `RateLimitTracker` (`src/ratelimit.rs:28-239`) only tracks HTTP `429` (`dispatch.rs:864-870, 1268-1274`) and optional `X-RateLimit-Remaining: 0`. Connection refused, TLS failures, timeouts, and persistent 5xx write no cross-request cooldown state.
   - `EwmaTracker::record_failure_with_limit` (`src/routing.rs:124`) guards `if entry.ewma > 0.0`, so a dead tier that has never succeeded stays at `ewma = 0.0` across unlimited failures.
   - Embedded errors in HTTP 200 bodies/streams (`dispatch.rs:179-191, 217-229`) always map to `TryRequestError::Other`, never `RateLimited` or `Rejected`.
3. **Premature stream commit & premature success accounting:**
   - `check_stream_for_embedded_error` (`src/router/dispatch.rs:145-236`) commits HTTP 200 as soon as *any* non-empty SSE `data:` frame arrives (`dispatch.rs:174-195`), including `event: ping`, empty `message_start`, or role-only OpenAI chunks.
   - `handle_messages_inner` calls `timer.finish_success_with_limit` and `sticky_sessions.remember` (`src/router/mod.rs:947-968`) before the stream finishes, recording fast EWMA success and pinning stickiness even if frame #2 hits `stream_idle_timeout`.
4. **Multi-hop protocol translation & legacy `src/transform/` divergence:**
   - `/v1/responses` hops `Responses -> OpenAI Chat -> InternalRequest -> AnthropicRequest -> OpenAI/Anthropic -> AnthropicResponse -> OpenAI Chat -> Responses` (`handler.rs:206` -> `openai_compat.rs:694` -> `encoders/mod.rs:25`).
   - Legacy `src/transform/openai_to_anthropic/mod.rs` is still invoked directly by `encoders/anthropic.rs:85` (and registered in `TransformerRegistry`) while diverging from `openai_compat.rs:81-82` (`tool_choice: "none"` dropped vs `{"type": "none"}`, string `"any"` vs `{"type": "any"}`).
   - `AnthropicToOpenAiResponseTransformer` (`src/transform/anthropic_to_openai.rs:438, 473`) injects internal `reasoning_block_index` and `reasoning_signature` keys into Chat Completions delta chunks as an out-of-band channel for `ResponsesStreamConverter`.
   - `redacted_thinking` is dropped in `translate_request.rs:383-386` and `openai_compat.rs:204-224`; Gemini `thought_signature` is stripped during translation and reconstructed via an out-of-band `ThoughtSignatureCache`.
5. **Immutable boot-time `Config` requiring process restarts for routing edits:**
   - `AppState` (`src/router/types.rs:74`) holds `Config` by value; `spawn_quota_pollers` (`src/quota.rs:303-335`) has no cancellation tokens; `GpRequestRouter` (`src/gp_router.rs:95-101`) and `StickySessionTracker` (`src/main.rs:501`) snapshot config once at boot.

---

## 2. Highest-Leverage Patterns to Adopt (with Primary-Source Citations)

### A. Single RAII Stream Guard + Zero-Spawn Pull Pipeline + Semantic Pre-Commit Gate
- **From TensorZero (`crates/reqwest-sse-stream/src/lib.rs:40-162`, `providers/helpers.rs:1021-1067`, `providers/anthropic.rs:508-530, 1709-1740`, `model.rs:858-864, 1077-1141`):**
  - Build upstream SSE parsing and protocol adaptation as pull-based `async_stream::stream!` combinators (zero chained `tokio::spawn` per hop).
  - Providers return `Ok(None)` (skip yielding) on `Event::Open`, `ping`, empty `message_start`, and `[DONE]`.
  - Wrap the provider stream in `.peekable()` and run `peek_first_chunk` **inside** the TTFT timeout and **before** returning Axum `Sse::new(...)` so empty streams, transport drops, and pre-content errors still fail over to the next tier.
- **From Agent-Router (`internal/translator/translator.go:84-119`, `internal/extproc/processor_impl.go:576-587, 646-671`, `internal/metrics/metrics.go:143-289`):**
  - Model embedded 200 SSE errors as typed sentinels carrying a formatted terminal SSE error frame plus a `stream_terminated` guard that drops trailing upstream bytes.
  - Track cumulative streaming `TokenUsage` with explicit `Option<u64>` presence flags (`Override`, never clobbering `message_start` fields on sparse `message_delta`) and normalize prompt/cache tokens once (`splitPromptTokens` / `ExtractTokenUsageFromExplicitCaching`).
  - Defer `AttemptTimer` success and `StickySessionTracker::remember` to the single outer `ResponseStreamGuard` on clean completion (`ActiveRequestGuard` + `ActiveStreamGuard` + `AdmissionPermit` + `AppState.active_streams` owned together, eliminating double-counting and premature drops).

### B. Failure-Class Cooldowns & Circuit Breaking (Beyond 429)
- **From LiteLLM (`router_utils/cooldown_handlers.py:361-407, 565-655`, `router_strategy/lowest_latency.py:61-68, 389-436`, `router_utils/fallback_event_handlers.py:34-62`):**
  - Extend `RateLimitTracker` into a per-route `HealthTracker` / `CircuitBreaker` (closed -> open cooldown -> half-open single probe):
    - Cool down immediately on `429` (when alternatives exist) and `401`/`402`/`404`/`408` (excluding caller-blamed errors).
    - Cool down on connection refused, TLS errors, timeouts, and 5xx after a small consecutive-failure threshold (avoiding LiteLLM's footgun of exempting `"APIConnectionError"` at `cooldown_handlers.py:378-382`).
    - Never cool down on client `400`/`422` payload rejections.
  - Seed a real latency penalty in `EwmaTracker::record_failure_with_limit` even when `ewma == 0.0` (avoiding both `ccr-rust`'s `0.0` bug and LiteLLM's unseen-zero bug at `lowest_latency.py:616-619`).
  - Keep a per-request `AttemptedTargets` set across sweeps and fast-fail non-retryably when prompt tokens exceed every tier's limit (avoiding wasted `retrySweeps`).

### C. Two-Tier `ArcSwap` Hot Reload + `CancellationToken` Lifecycle
- **From TensorZero (`crates/clippy.toml:8`, `endpoints/inference.rs:208-219`, `endpoints/internal/config_toml.rs:222-296`, `gateway/src/main.rs:595-601, 802-829`) and Agent-Router (`internal/extproc/server.go:65, 96-103, 159-163`, `internal/filterapi/runtime.go:77-149`):**
  - Split `AppState` into boot-time infra (`ListenerConfig`, shared `reqwest::Client`, `CancellationToken`, `TaskTracker`, metrics/circuit-breaker stores) vs hot-swappable `ArcSwap<RuntimePolicy>` (`Providers`, `RouterConfig`, `Presets`, `ClientApiKey`, `Arc<TransformerRegistry>`).
  - Extract an immutable per-request `Arc<RuntimePolicy>` once via Axum `FromRef` (enforced with Clippy `disallowed-types` so handlers never read two different snapshots mid-request).
  - Reload via two-phase `prepare + validate -> infallible ArcSwap::store`, cancelling old `spawn_quota_pollers` via child `CancellationToken`s and rebuilding `GpRequestRouter` if `backend_tiers()` changed. In-flight streams finish cleanly on their old snapshot with zero listener restarts.

### D. Single Canonical IR + Inline Scoped `Thought` + Retire Legacy `src/transform/`
- **From TensorZero (`crates/tensorzero-inference-types/src/lib.rs:245-283, 482-490, 1110-1132`, `model.rs:671-757`, `providers/gcp_vertex_gemini/mod.rs:2295-2360, 2562-2585`), Agent-Router (`internal/translator/responses_helper.go:1092-1260`, `openai_helper.go:895-956`), and LiteLLM (`llms/anthropic/chat/transformation.py:2847-2867`, `router_utils/pre_call_checks/encrypted_content_affinity_check.py:575-713`):**
  - Replace `AnthropicRequest` + `InboundPassthrough` with a protocol-neutral `CanonicalRequest<'a>` using `Cow<'a, ...>` and typed `ContentBlock::{Text, ToolCall, ToolResult, File, Thought, Unknown}` where `Thought` carries `text`, `signature`, `summary`, and `provider_type` inline.
  - Filter foreign-provider `Thought` blocks via `Cow` pre-dispatch instead of mutating raw JSON in `provider_overrides.rs`; carry Gemini `thought_signature` inline via lookahead pairing (keeping `skip_thought_signature_validator` fallback for cross-provider tool turns) so `ThoughtSignatureCache` can eventually shrink or retire.
  - Apply LiteLLM's `drop_thinking_without_replayed_blocks` rule on Anthropic requests (only disable `thinking` when *no* assistant turn carries `thinking_blocks`), and Agent-Router's `deferToolDelta` coalescing when translating interleaved OpenAI parallel tool deltas into Anthropic `tool_use` blocks.
  - Retire `src/transform/{anthropic,openai_to_anthropic,anthropic_to_openai}` once canonical encoders and pull-based stream adapters cover all three wire formats (`/v1/messages`, `/v1/chat/completions`, `/v1/responses`).

### E. Composable Routing Strategy Tree (Optional Phase 5)
- **From Portkey (`src/types/requestBody.ts:22-39, 186-225`, `src/handlers/handlerUtils.ts:476-834`):**
  - Replace interacting flat booleans (`strictTierOrder`, `ignoreDirect`, `strictDirect`) with a typed immutable `RouterNode` enum (`Single | Fallback | Weighted | Conditional`) with top-down config inheritance and a distinct non-fallback `GatewayError` class, while keeping `ccr-rust`'s dynamic `tierGates` and `retrySweeps` as explicit outer/predicate layers.

---

## 3. Patterns Explicitly NOT to Copy

- **TensorZero:** ClickHouse/Postgres dual-write DB persistence (`UnwrittenConfig`), fail-closed DB-backed ticket `RateLimitingManager`, A/B `Variant`/`Experimentation` MiniJinja engine, blind fallback on 4xx `InferenceClient` errors, and `unbounded_channel` stream draining.
- **Agent-Router:** Envoy `ext_proc` bidirectional gRPC, `DynamicMetadata` `structpb`, sharded k8s `ConfigBundle` YAML reassembly, CEL cost evaluation, and xDS RateLimit descriptor trees.
- **LiteLLM:** Unseen deployment latency initialized to `0`, `"APIConnectionError"` exempt from cooldowns, mutating caller `metadata` dicts (leaks to Anthropic), fixed UTC-minute rate buckets, and `SINGLE_DEPLOYMENT_TRAFFIC_FAILURE_THRESHOLD = 1000`.
- **Portkey:** Untyped dot-path JSON mutation (`setNestedProperty`), recomputing `generationConfig` N times per request, detached `TransformStream` IIFEs swallowing errors, and mutating target weights in place.

---

## 4. Recommended Phased Hardening Order for `ccr-rust`

| Phase | Target | Concrete Payoff |
| --- | --- | --- |
| **1** | **Single RAII stream guard + EWMA `0.0` fix + non-429 circuit breaker** | Fixes `:3457` `active_streams` double-count, `active_requests` early drop, `RetryBudget` collapse, dead-tier `ewma = 0.0`, and repeated hammering of refused/5xx upstreams. Small, high-value, low-risk PR. |
| **2** | **`Peekable` semantic pre-commit gate + deferred success metrics** | Eliminates premature commit on `ping`/empty `message_start`, classifies embedded 200 errors into `RateLimited`/`Rejected`, and defers EWMA/stickiness success until clean stream completion. |
| **3** | **`ArcSwap<RuntimePolicy>` + `SIGHUP`/admin reload + cancellable quota pollers** | Eliminates listener restarts for tier/policy/key changes (no more idle-drain races or restart outages for config edits). |
| **4** | **Canonical IR + pull-based SSE combinators + retire `src/transform/*`** | Removes 4-task `tokio::spawn` chains, multi-hop `Responses -> Chat -> Anthropic -> OpenAI` translation, legacy divergence, and `reasoning_block_index` leaks on `/v1/chat/completions`. |
| **5** | **Declarative `RouterNode` strategy tree** (optional) | Replaces interacting flat routing booleans once Phases 1–4 are stable. |
