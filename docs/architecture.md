# CCR-Rust Architecture & Hardening Plan

Single living plan for hardening `ccr-rust` from its current state (`main`) toward a zero-restart, canonical-IR, fault-isolated local LLM router.

## Philosophy & Priority Ordering

Correctness and stream fidelity come first, followed by fault isolation (never letting one dead or degraded provider stall healthy traffic), followed by zero-downtime operability (hot-reloading routing policy without dropping active streams), followed by code simplicity (one translation path per wire format, no diverging legacy duplicates). Every change ships as a small, verifiable, offline-testable PR under the SLOC ratchet (`scripts/check_sloc.py`).

## Ownership Boundaries

| Boundary | Owning Module(s) | Responsibility |
| --- | --- | --- |
| Boot-time process infra | `src/main.rs`, `src/config/mod.rs`, `src/metrics/` | Listeners, shared `reqwest::Client`, `CancellationToken`/`TaskTracker`, Prometheus registry |
| Hot-reloadable routing policy | `src/config/{types,validate,model_map}.rs` (Phase 3: `ArcSwap<RuntimePolicy>`) | Providers, router rules, presets, client API key, external plugins |
| Selection, health & admission | `src/router/selection.rs`, `src/routing.rs`, `src/ratelimit.rs`, `src/circuit_breaker.rs` (Phase 1), `src/admission.rs`, `src/quota.rs`, `src/stickiness.rs` | Candidate ordering, EWMA latency, 429 cooldowns, non-429 circuit breaking, AIMD admission, quota gates |
| Dispatch & pre-commit failover | `src/router/mod.rs`, `src/router/dispatch.rs`, `src/retry_budget.rs` | Retry sweeps, request deadlines, semantic pre-commit gate (Phase 2), stream guard lifetime |
| Protocol codecs & streaming | `src/router/encoders/`, `src/router/openai_compat.rs`, `src/router/responses_api/`, `src/router/streaming/` (Phase 4: canonical IR, retiring `src/transform/*`) | Inbound parsing, outbound encoding, pull-based SSE translation, inline thought/signature preservation |
| Machine policy & watchdogs | `scripts/ccr_fallback_policy.py`, `scripts/ccr_anomaly.py`, toolbelt `ccr-listener-watchdog` / `ccr-service-restart` | Consumer config derivation, launcher exec preflight/re-inode, external health alerts |

## Open Choices

| Topic | Current position | Decision gate |
| --- | --- | --- |
| Circuit-breaker scope & thresholds (Phase 1) | **Implemented (PR `feat/phase1-hardening`):** Per-route `Closed / Open(cooldown) / HalfOpen(1 probe)` in `src/circuit_breaker.rs` with RAII `ProbeGuard`, wired into `AppState`/`router/mod.rs`/`dispatch.rs`; immediate open on 401/402/404/408, thresholded (3) on transport/5xx/timeout, no-op on client 400/422, fail-open to shortest remaining cooldown when all routes are open | Verified offline by `circuit_breaker` (8 unit tests) + `tests/test_circuit_breaker.rs` (3 integration tests) |
| Stream guard ownership (Phase 1) | **Implemented (PR `feat/phase1-hardening`):** Single `ActiveStreamGuard` per upstream stream (removed duplicate in `openai_compat.rs`), wired `AppState.active_streams` via `tokio::task_local!` scope, attached `ActiveRequestGuard` to SSE `GuardedBodyStream`, added `tx.closed()` cancellation in `responses_api.rs` | Verified offline by `tests/test_stream_guards.rs` (5 integration tests covering `/v1/messages`, `/v1/chat/completions`, `/v1/responses` clean completion & early paused client drop) |
| Semantic pre-commit gate (Phase 2) | **Implemented (`feat/phase2-hardening`):** Holds HTTP 200 until first semantic content/tool/terminal delta via `src/router/precommit.rs` (skipping `ping` and empty `message_start`), classifies embedded 200 errors into `RateLimited`/`Rejected`/`Other`, and defers EWMA, stickiness, and `CircuitAttempt` settlement until stream completion or failure via `src/sse/completion.rs` (`StreamCompletionHook`, keeping model-emitted invalid tool arguments and unsettled client disconnects non-tripping for transport `CircuitBreaker`) | Verified offline by `precommit::tests`, `sse::completion::tests`, `tests/test_precommit_failover.rs`, and `tests/test_deferred_stream_metrics.rs` |
| Config hot-reload trigger (Phase 3) | `ArcSwap<RuntimePolicy>` + Axum `FromRef` request snapshot + `SIGHUP` and authenticated `POST /admin/reload` + `CancellationToken` quota pollers | Integration test swapping tier chain while an SSE stream stays open (in-flight stream finishes on old policy, new request uses new policy, zero dropped connections) |
| Canonical IR vs direct pairs (Phase 4) | Single `CanonicalRequest<'a>` / `ContentBlock::Thought { text, signature, summary, provider_type }` (TensorZero model) + pull-based `async_stream` combinators, retiring legacy `src/transform/{anthropic,openai_to_anthropic,anthropic_to_openai}` | Parity tests across `/v1/messages`, `/v1/chat/completions`, `/v1/responses` x Anthropic/OpenAI/Gemini with zero out-of-band `reasoning_block_index` leaks |
| Declarative `RouterNode` tree (Phase 5) | Deferred until Phases 1–4 land | Re-evaluate once Phase 3 hot-reload and Phase 4 IR simplify `RouterConfig` |

## Contracts to Preserve

- `scripts/check_sloc.py` stays green on every PR (re-pin `TOTAL_CEILING` only with measured totals and dated rationale; never breach per-file hotspot ceilings without splitting).
- Offline verification (`cargo test --offline`, `cargo fmt --check`, `ruff check`, `python3 scripts/check_sloc.py`) must pass cleanly without WAN access.
- `ccr-rust` owns model routing and admission; `arbiter` owns worktrees, refs, ports, and launchd service restarts.
- Never install `~/.cargo/bin/ccr-rust` with in-place `cp`; always use `cargo install --path . --force --locked` (atomic rename, fresh inode) followed by idle-gated `ccr-service-restart`.
- Workers' green unit tests are never integration acceptance; the coordinator integrates worktrees, runs full verification, and manages live restarts.

## Work Log

### 2026-12-09 — External Router Audit & Phase 1 Kickoff
- Completed 5 parallel primary-source audits (`ccr-rust` `71c642d`, `tensorzero` `62eb8f6`, `agent-router` `fe8c06f`, `litellm` `2eb1421`, `portkey-gateway` `669825c`); full citations recorded in [evidence/external-router-audit-20261209.md](../evidence/external-router-audit-20261209.md).
- Standing up Phase 1 in two file-disjoint worktrees (`phase1-circuit-breaker` and `phase1-stream-guards`) plus read-only Phase 2/3 prep, managed from the coordinator session.
- Integrated Phase 1 (`feat/phase1-hardening`): merged Phase 1A (`EwmaTracker` initial failure penalty + `src/circuit_breaker.rs`) and Phase 1B (single-count `ActiveStreamGuard` + `AppState.active_streams` + SSE-lifetime `ActiveRequestGuard`), wired `CircuitBreaker` into `AppState`/`router/mod.rs`/`dispatch.rs`, added `tx.closed()` cancellation in `responses_api.rs`, added `tests/test_circuit_breaker.rs` and `tests/test_stream_guards.rs`, and verified full offline suite (1,101 passed, 0 failed, `clippy --all-targets -D warnings` clean, `check_sloc.py` `53382/53382` with zero hotspot breaches). Ready for Phase 2 (semantic pre-commit gate + deferred success metrics) and Phase 3 (`ArcSwap<RuntimePolicy>` hot-reload; both `arc-swap` and `tokio-util` `rt` confirmed cached offline in `Cargo.lock`).

### 2026-12-10 — Phase 2 Hardening Integration (Semantic Pre-Commit Gate & Deferred Stream Completion)
- Integrated Phase 2 (`feat/phase2-hardening`) with `main` (`d78f168`, PR #98 `CircuitAttempt` hardening): added `src/router/precommit.rs` (semantic pre-commit gate + embedded HTTP 200 error classification) and `src/sse/completion.rs` (`StreamCompletionHook` unified with `CircuitAttempt` so streams settle `CircuitBreaker`, `EwmaTracker`, and `StickySessionTracker` at most once on EOF/timeout/transport error, drop unsettled on early client disconnect, and drop `CircuitAttempt` unsettled on model-emitted `has_invalid_arguments` without tripping transport CB).
- Extracted `dispatch_attempt` / `try_request_scoped` into `src/router/dispatch.rs` so `router/mod.rs` remains below its hotspot ceiling. Ready for Phase 3 (`ArcSwap<RuntimePolicy>` hot-reload).
