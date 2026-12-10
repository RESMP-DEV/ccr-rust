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
| Circuit-breaker scope & thresholds (Phase 1) | **Merged (`RESMP-DEV/ccr-rust#98`, `d78f168`):** Per-route `Closed / Open(cooldown) / HalfOpen(1 probe)` in `src/circuit_breaker.rs` with generation/probe-scoped `CircuitAttempt` leases, bounded route eviction, immediate open on 401/402/404/408, thresholded (3) on transport/5xx/timeout, no-op on client 400/422, dynamic fail-open fallback | Verified offline by `circuit_breaker` unit tests + `tests/test_circuit_breaker.rs` (1,118/1,118 tests passing before merge) |
| Stream guard ownership (Phase 1) | **Merged (`RESMP-DEV/ccr-rust#98`, `d78f168`):** Single `ActiveStreamGuard` per upstream stream (removed duplicate in `openai_compat.rs`), wired `AppState.active_streams` via `tokio::task_local!` scope, attached `ActiveRequestGuard` to SSE `GuardedBodyStream` with client-facing transfer, added `tx.closed()` cancellation in `responses_api.rs` | Verified offline by `tests/test_stream_guards.rs` (5 integration tests covering `/v1/messages`, `/v1/chat/completions`, `/v1/responses` clean completion & early paused client drop) |
| Semantic pre-commit gate (Phase 2) | **Merged (`RESMP-DEV/ccr-rust#99`, `1a42974`):** Holds HTTP 200 until first semantic content/tool/terminal delta via `src/router/precommit.rs` (skipping `ping`, empty `message_start`, empty `content_block_start`, and unknown Anthropic events/deltas), classifies embedded 200 errors into `RateLimited`/`Rejected`/`Other`, and defers EWMA, stickiness, and `CircuitAttempt` settlement until stream completion or failure via `src/sse/completion.rs` (`StreamCompletionHook`, keeping model-emitted invalid tool arguments and unsettled client disconnects non-tripping for transport `CircuitBreaker`) | Verified offline by `precommit::tests` (11/11), `sse::completion::tests`, `tests/test_precommit_failover.rs` (10/10), and `tests/test_deferred_stream_metrics.rs` (3/3) |
| Config hot-reload (Phase 3) | **Merged across 3 PRs (3A `#100` `16cb311`, 3B `#101` `4bf9a26`, 3C `#102`):** `ArcSwap<RuntimePolicy>` + immutable `BootInfraSummary` + `AppState::from_config` + fail-closed `require_client_auth` + cancellation-safe `ReloadCoordinator` + `SIGHUP` + loopback-only `POST /admin/reload` + `QuotaPollerSupervisor` | Verified offline across all 38 test suites (`1,178 passed; 0 failed; 1 ignored`, including 7/7 `tests/test_hot_reload.rs` concurrent SSE reload, fail-closed auth-drop, 500 I/O, CSRF/loopback gating, and isolated child `SIGHUP`) |
| Canonical IR vs direct pairs (Phase 4) | Single `CanonicalRequest<'a>` / `ContentBlock::Thought { text, signature, summary, provider_type }` (TensorZero model) + pull-based `async_stream` combinators, retiring legacy `src/transform/{anthropic,openai_to_anthropic,anthropic_to_openai}` | Parity tests across `/v1/messages`, `/v1/chat/completions`, `/v1/responses` x Anthropic/OpenAI/Gemini with zero out-of-band `reasoning_block_index` leaks |
| Declarative `RouterNode` tree (Phase 5) | Deferred until Phases 1–4 land | Re-evaluate once Phase 3 hot-reload and Phase 4 IR simplify `RouterConfig` |

## Phase 3 Specification: Zero-Restart Hot-Reload

Phase 3 lets `ccr-rust` pick up routing, credential, tier, retry, plugin, preset, and quota-source edits without restarting the process or dropping active SSE streams. Process-level infrastructure (TCP listeners, the shared `reqwest::Client` pool, Redis persistence, and body/timeout ceilings baked into boot layers) stays pinned until an explicit idle-gated restart (`ccr-service-restart`).

### 1. Reloadable vs Boot-Only Configuration Matrix

Every field in `ConfigFile` (`src/config/mod.rs`) falls into one of two explicit classes. Boot-only fields are captured once at startup in an immutable `BootInfraSummary` (`src/config/policy.rs`); every subsequent reload diffs the newly parsed file against that original boot snapshot (never against the previous reload) so ongoing drift stays visible and reverting a boot-only edit back to the live boot value clears the warning cleanly.

| Class | Config fields | Reload behavior |
| --- | --- | --- |
| **Hot-reloadable (`RuntimePolicy`)** | `Providers` (`name`, `api_base_url`, `api_key`, `models`, `pricing`, `modelPricing`, `modelMap`, `protocol`, `anthropic_version`, `auth_header`, `transformer`, `tier_name`, `extra_headers`, `honor_ratelimit_headers`, `allow_streaming`, `force_reasoning_effort`, `force_adaptive_thinking`, `maxInflight`, `maxInflightTokens`) | Swapped atomically via `ArcSwap<RuntimePolicy>`; new requests see updated providers immediately while in-flight requests finish on their captured `Arc<RuntimePolicy>`. |
| **Hot-reloadable (`RuntimePolicy`)** | `Router` (`default`, `background`, `think`, `tiers`, `modelAliases`, `forceNonStreaming`, `ignoreDirect`, `strictDirect`, `strictTierOrder`, `webSearch`, `tierRetries`, `retrySweeps`, `retryBudgetPercent`, `requestDeadlineMs`, `stickySessions.enabled`, `hedging`, `presets`, `batching`, `topK`, `routingTemperature`, `gpRouting`, `tierGates`), `SSE_BUFFER_SIZE`, `Presets`, `Plugins` | Swapped atomically inside `RuntimePolicy`; `TransformerRegistry` is rebuilt from `Plugins`; `GpRequestRouter` is preserved (`Arc::ptr_eq`) when both `gpRouting` and `backend_tiers()` are unchanged, otherwise rebuilt. |
| **Hot-reloadable (Poller swap)** | `Router.quotaSources` | After `policy.store(...)`, the reload coordinator stops the active `QuotaPollerSupervisor`, calls `QuotaTracker::retain_sources` to prune removed source keys, and spawns fresh pollers for the new set. |
| **Hot-reloadable (Auth guarded)** | `CLIENT_API_KEY` | Rotated live on `require_client_auth` when `AUTH_PORT` is active at boot. Dropping `CLIENT_API_KEY` while `boot_infra.auth_port.is_some()` is rejected fail-closed (`ReloadError::AuthInvariant`). |
| **Boot-only (`BootInfraSummary`)** | `HOST`, `PORT`, `AUTH_HOST`, `AUTH_PORT`, `API_TIMEOUT_MS`, `PROXY_URL`, `MAX_REQUEST_BODY_BYTES`, `POOL_MAX_IDLE_PER_HOST`, `POOL_IDLE_TIMEOUT_MS`, `Persistence`, `DebugCapture`, `Router.stickySessions.ttlMs` | Kept pinned to boot values (`reqwest::Client` reused via `Config::from_file_reusing_client`; `max_request_body_bytes` and `boot_infra` pinned on `AppState` so `DefaultBodyLimit`, `handle_responses`, and EWMA timeout capping never split-brain). Changes succeed with explicit warnings in logs and the reload JSON report. |

### 2. Request Snapshot & Live State Continuity

- **Single snapshot per request**: `AppState` replaces `config`, `gp_router`, and `transformer_registry` with `pub policy: Arc<ArcSwap<RuntimePolicy>>`, plus immutable `pub boot_infra: Arc<BootInfraSummary>` and `pub max_request_body_bytes: usize`. Every handler (`handle_messages_scoped`, `list_models`, `list_presets`, `handle_preset_messages`, `health`, `require_client_auth`) loads `let policy = state.policy.load_full();` once at entry and threads `&policy.config`, `&policy.transformer_registry`, and `&policy.gp_router` through every retry sweep, hedge, and `.await` point. No `arc_swap::Guard` is ever held across `.await` or attached to an SSE stream.
- **State continuity across reloads**:
  - `QuotaTracker`: explicitly pruned via `retain_sources` after the previous `QuotaPollerSupervisor` drains.
  - `GpRequestRouter`: reused intact when `gp_routing` and `backend_tiers()` are unchanged; rebuilt cleanly when either changes.
  - `TransformerRegistry`: rebuilt atomically inside `RuntimePolicy`; in-flight streams finish on their captured `Arc<TransformerRegistry>`.
  - `CircuitBreaker`, `EwmaTracker`, `RateLimitTracker`, `AdmissionTracker`, `StickySessionTracker`, `ThoughtSignatureCache`: preserved intentionally across reloads so a routing or credential tweak never wipes active circuit trips, 429 cooldowns, EWMA latency history, conversation stickiness, or Gemini thought signatures. `AdmissionTracker` re-clamps `max_inflight` and `max_inflight_tokens` dynamically on each acquire; `CircuitBreaker` stays memory-bounded by its route cap (`max_routes`).

### 3. Security Boundaries & Fail-Closed Invariants

1. **Authenticated listener cannot become open-door**: `require_client_auth` (`src/client_auth.rs`) is mounted only on `auth_app` and switches from `is_none_or` to fail-closed `is_some_and`. Independently, `RuntimePolicy::reload_from_file` returns `ReloadError::AuthInvariant` if `boot_infra.auth_port.is_some()` and the reloaded config omits `CLIENT_API_KEY` (even if the operator also removed `AUTH_PORT` in the file, since the running auth listener remains bound until restart).
2. **Local-only reload endpoint with CSRF protection**: `POST /admin/reload` is mounted only inside the `!authenticated` branch of `build_router` (`src/main.rs`), never on Cloudflare-tunneled `auth_app` (where it returns `404 Not Found`). It accepts no request-supplied path parameter and always reloads the startup `config_path` (absolutized against `current_dir()` at boot without `fs::canonicalize` so symlink swaps and atomic rename writes resolve to the updated file). Because `local_app` attaches `CorsLayer::permissive()`, `POST /admin/reload` rejects any non-loopback `Origin` header with `403 Forbidden`.
3. **Atomic fail-closed error handling**: disk read errors, malformed JSON, missing `${VAR}` credential expansions, router/provider validation errors, feature/KPLS build errors (`ReloadError::BuildSupport`), and auth-invariant errors (`ReloadError::AuthInvariant`) leave `ArcSwap<RuntimePolicy>`, `QuotaPollerSupervisor`, and `QuotaTracker` completely untouched. `POST /admin/reload` returns HTTP `400 Bad Request` (validation/config/auth) or `500 Internal Server Error` (I/O) with a structured error payload; `SIGHUP` logs the error at `error` level and continues serving the prior policy.

### 4. Reload Coordinator & Poller Swap Protocol (`src/reload.rs`)

A dedicated `ReloadCoordinator` owns `config_path: PathBuf`, `boot_infra: Arc<BootInfraSummary>`, `reload_lock: tokio::sync::Mutex<()>`, `generation: AtomicU64`, and `quota_supervisor: tokio::sync::Mutex<Option<QuotaPollerSupervisor>>`. Both `SIGHUP` (`#[cfg(unix)]`, `SignalKind::hangup()`) and `POST /admin/reload` invoke the same serialized `coordinator.reload().await` transaction:

1. Acquire `reload_lock` so concurrent `SIGHUP` and HTTP reload triggers never interleave.
2. Snapshot `current_policy = state.policy.load_full()` and run `RuntimePolicy::reload_from_file(&config_path, http_client, &boot_infra, &current_policy)` inside `tokio::task::spawn_blocking` (fail-closed on error).
3. Atomically publish `state.policy.store(Arc::new(next_policy))`.
4. Stop the previous `QuotaPollerSupervisor` (`old.stop().await`: cancels `CancellationToken`, drains `TaskTracker`).
5. Prune removed quota sources via `state.quota_tracker.retain_sources(&active_sources)` (race-free because step 4 drained all prior pollers; `run_quota_poller_loop` also checks `cancel.is_cancelled()` before updating `QuotaTracker`, and `Drop` on `QuotaPollerSupervisor` cancels its token as a safety net).
6. Spawn the new `QuotaPollerSupervisor::spawn(&next_config, state.quota_tracker.clone())`, bump `generation`, log the summary and any boot-only warnings, and return a JSON `ReloadReport` (`status`, `generation`, `providers`, `tiers`, `quota_sources`, `gp_router_reused`, `warnings`, `duration_ms`).

On process shutdown (`SIGINT`/`SIGTERM`), `run_server` calls `coordinator.shutdown().await` to cancel and drain active quota pollers cleanly.

### 5. Phase 3 PR Segmentation

| Slice | Branch | File Ownership | SLOC & Dependency Notes | Acceptance Gate |
| --- | --- | --- | --- | --- |
| **Phase 3A: Policy & Supervisor Foundation** | `feat/phase3-hot-reload` | `Cargo.toml`, `Cargo.lock`, `src/config/{policy,mod,types}.rs`, `src/debug_capture.rs`, `src/quota.rs`, `scripts/check_sloc.py`, `docs/architecture.md` | Conflict-free with PR #99 Rust files (`src/router/*`, `src/main.rs`, `src/client_auth.rs` untouched). Uses offline-cached `arc-swap 1.9.1` and `tokio-util 0.7` (`rt`). | Offline `fmt`, `check_sloc.py`, `ruff`, `clippy --all-targets -D warnings`, `--locked`, `--no-default-features`, and unit tests covering client reuse, unchanged/changed GP preservation, boot-infra diffing across multiple reloads, fail-closed `AuthInvariant`, invalid config rejection, and `QuotaPollerSupervisor` `stop`/`Drop`. |
| **Phase 3B: `AppState` `ArcSwap` Snapshot Wiring & Builder** | `feat/phase3b-appstate-arcswap` (after PR #99 + 3A merge) | `src/router/types.rs`, `src/router/mod.rs`, `src/router/responses_api/handler.rs`, `src/client_auth.rs`, `src/main.rs` (boot state only), `tests/*.rs` (`AppState::from_config` migration) | `src/router/mod.rs` has tight SLOC headroom (1,927 ceiling); keep handler snapshot wiring minimal and place `AppState::from_config` + `with_*` builders in `src/router/types.rs`. Switches `require_client_auth` to fail-closed `is_some_and`. | Full offline test suite (all 1,143+ tests) + integration test proving mid-flight `state.policy.store(...)` isolates in-flight requests from subsequent requests and updates `CLIENT_API_KEY` live. |
| **Phase 3C: `ReloadCoordinator`, `SIGHUP`, & Local `POST /admin/reload`** | `feat/phase3c-reload-triggers` (after 3B merges) | `src/reload.rs` (new), `src/lib.rs`, `src/main.rs` (`SIGHUP`, local-only `/admin/reload`, shutdown drain), `tests/test_hot_reload.rs` (new), `scripts/check_sloc.py` | Isolating `ReloadCoordinator` and the HTTP handler in `src/reload.rs` keeps `src/router/mod.rs` and `src/main.rs` comfortably under SLOC bounds. | Integration tests proving: (1) open SSE stream finishes on old tier while concurrent new request routes on reloaded tier, (2) invalid JSON/validation/auth-drop fails closed with HTTP 400 preserving prior policy, (3) boot-only diff returns 200 with warnings, (4) `/admin/reload` is `404` on `auth_app` and `403` on non-loopback `Origin`, (5) `SIGHUP` triggers reload, (6) quota pollers stop, prune, and respawn cleanly. |
| **Live Rollout** | `main` (post-PR #99 / Phase 3) | Live `~/.cargo/bin/ccr-rust` + launchd listeners (`3456`, `3457`, `3458`, `3461`) | Build with `cargo install --path . --force --locked` (log-file redirected, never piped) and deploy via `ccr-service-restart <service> --wait 5m --json`. | All 4 listeners healthy on new inode; live `:3457` verifies `1:1` `active_requests`/`active_streams`; live `POST /admin/reload` returns `200` with zero dropped connections. |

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

### 2026-12-10 — Phase 1 & 3A Landed, Phase 2 Hardening (#99), and Phase 3 Segmented (3A -> 3B -> 3C)
- Resolved all 22 CodeRabbit and Kilo review threads on PR #98 (`4e1bfcb`, 1,118 tests passing) and merged Phase 1 into `main` (`d78f168`).
- Merged Phase 3A (`RESMP-DEV/ccr-rust#100`, `16cb311`) with the concrete Phase 3 specification above and opened stacked PRs `#101` (Phase 3B) and `#102` (Phase 3C).
- Integrated Phase 2 (`feat/phase2-hardening`, `#99`) with `main`: added `src/router/precommit.rs` (semantic pre-commit gate + embedded HTTP 200 error classification) and `src/sse/completion.rs` (`StreamCompletionHook` unified with `CircuitAttempt` so streams settle `CircuitBreaker`, `EwmaTracker`, and `StickySessionTracker` at most once on EOF/timeout/transport error, drop unsettled on early client disconnect, and drop `CircuitAttempt` unsettled on model-emitted `has_invalid_arguments` without tripping transport CB). Extracted `dispatch_attempt` / `try_request_scoped` into `src/router/dispatch.rs` so `router/mod.rs` remains below its hotspot ceiling.
- Merged Phase 2 (`#99`, `1a42974`), Phase 3B (`#101`, `4bf9a26`), and Phase 3C (`#102`), verified full offline integration (`1,178 passed; 0 failed; 1 ignored` across 38 test suites, `57730/57730` SLOC, zero hotspot breaches), and rolled live `ccr-rust` production listeners onto the integrated Phases 1–3 build.
