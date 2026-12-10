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
| Circuit-breaker scope & thresholds (Phase 1) | Per-route `Closed / Open(cooldown) / HalfOpen(1 probe)` in `src/circuit_breaker.rs`; immediate cooldown on 401/402/404/408 (excluding caller-blamed), thresholded cooldown on connect/TLS/5xx/timeout, never on client 400/422; fail-open shortest-cooldown when all routes are open | Verified by unit + integration tests against mock refusing/503/400 upstreams |
| Stream guard ownership (Phase 1) | Single `ActiveStreamGuard` per upstream stream (remove duplicate in `openai_compat.rs`), wire `AppState.active_streams`, keep `ActiveRequestGuard` alive through SSE body drop | Live `:3457` / integration test proves `ccr_active_requests == 1`, `ccr_active_streams == 1`, `AppState.active_streams == 1` during open SSE and all return to `0` on close or client abort |
| Semantic pre-commit gate (Phase 2) | Hold HTTP 200 until first semantic content/tool/terminal delta (skipping `ping` and empty `message_start`), classify embedded 200 errors into `RateLimited`/`Rejected`/`Other`, defer EWMA/stickiness success until clean stream end | Mock SSE tests proving failover after `ping` + error frame #2 and no sticky pin on mid-stream idle timeout |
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
