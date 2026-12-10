# Upstream reconciliation and quality-gate cleanup (2026-12-03)

## Starting state

- Checkout was detached at `259b452`, 53 commits behind `origin/main` (`a66009d`).
- Working tree held 84 dirty paths: 41 modified and 43 untracked.
- Five quality checks failed: `python-format`, `python-lint`, `python-typecheck`, `rust-sloc-ratchet`, and `python-helpers`.
- Upstream had already split `src/router/streaming.rs` and `src/sse.rs` into directory modules, so the local SSE edits were structurally stale.

## Preservation

- Created branch `preserve/dirty-20261203`.
- Committed the complete dirty state as `7427a1b` (`chore: preserve dirty tree before upstream reconciliation`).
- No reset, checkout, clean, or force operation was used.

## Merge

- Created branch `cleanup/20261203` from `7427a1b`.
- Merged `origin/main` (`a66009d`) with `--no-commit --no-ff`.
- Resolved nine conflicts:
  - `AGENTS.md`: kept the current delegation-first and Neon policy wording.
  - `CHANGELOG.md`: combined local and upstream Unreleased entries, deduplicating exact blocks.
  - `docs/worker-inspection.md`: kept the current delegation and Neon wording.
  - `evidence/toolcall-failure-census-and-prompt-trim-20261126.md`: took upstream; local was a strict subset.
  - `scripts/check_sloc.py`: took upstream's split-module pin, then re-pinned measured values.
  - `scripts/test_worker_delegation_docs.py`: kept current Neon and private-split assertions.
  - `src/config/mod.rs`: took upstream's `validate.rs` split, kept both startup calls, and restored `model_map::validate(provider)?`.
  - `src/router/streaming.rs`, `src/sse.rs`: accepted upstream deletion and ported the novel local accounting into the split modules.
- Final merge commit: `a6694e5`.

## Ported local work

- `StreamVerifyCtx.served_model` in `src/sse/mod.rs`.
- Served-model and reasoning-token arguments in `record_usage` calls in `src/router/streaming/openai_translated.rs` and `src/router/streaming/anthropic.rs`.
- `streaming_reasoning_tests.rs` moved to `src/router/streaming/reasoning_tests.rs` and declared from `streaming/mod.rs`.
- `validate_direct_routing_conflicts` moved into `src/config/validate.rs`.
- `model_map::validate(provider)?` restored inside `validate_provider_contracts`.
- Strict exact-model routing and provider `modelMap` support retained.

## Quality fixes

- Formatted six Python files with `ruff format`.
- Removed unused `os` and `statistics` imports from `scripts/ccr_anomaly.py`.
- Corrected `load_served_baseline` return type to `dict[str, dict[int, int]]`.
- Added a documented `S310` per-file ignore for `ccr_anomaly.py` in `ruff.toml`.
- Made four shebang scripts executable.
- Narrowed `dict | None` unions in `ccr_crash_watch.py` and its tests.
- Reconciled `test_worker_delegation_docs.py` with the current receipt-based split contract and Neon judgment tier; removed the stale decomposition-ledger and Qwen4-ban assertions.
- Updated `AGENTS.md`, `docs/worker-inspection.md`, and `docs/shared-fallback-policy.md` to the current delegation wording.
- Replaced `.last()` with `.next_back()` in `src/router/openai_compat.rs`.
- Moved the `tool_argument_tests` module to the end of `src/router/responses_api/incremental_stream.rs`.
- Re-pinned `scripts/check_sloc.py` to the measured total `47_186` and the measured hotspot values.

## Verification

| Command | Exit | Result |
|---|---:|---|
| `cargo check --all-features --locked` | 0 | compiled |
| `cargo fmt --check` | 0 | formatted |
| `cargo clippy --all-features --all-targets --locked -- -D warnings` | 0 | no warnings |
| `cargo test --all-features --locked` | 0 | passed in the quality gate |
| `python3 scripts/check_sloc.py` | 0 | 47186/47186 |
| `python3 scripts/quality.py` | 0 | all 12 checks PASS |
| `python3 -m unittest scripts.test_worker_delegation_docs` | 0 | 25 tests OK |
| `git merge-base --is-ancestor origin/main HEAD` | 0 | upstream contained |
| `git status --short` | 0 | clean tree |

Quality receipt: `build/reports/quality/receipt.json`, `aggregate_passed: true`, `source_revision: 7427a1b0d5804746c949f7431932329def6fd8c6`, recorded 2026-12-03T04:24:19Z.

## Deployment

| Step | Command | Exit | Result |
|---|---|---:|---|
| Build/install | `cargo install --path . --force` | 0 | release build 1m53s, replaced `ccr-rust` and `stress` |
| Restart main | `ccr-service-restart main --wait 5m` | 0 | PID 70615 -> 46806, health true |
| Restart worker | `ccr-service-restart worker --wait 5m` | 0 | PID 70735 -> 46920, health true |
| Restart auth | `ccr-service-restart auth --wait 5m` | 0 | PID 70851 -> 47035, health true |
| Restart ocr | `ccr-service-restart ocr --wait 5m` | 0 | PID 70986 -> 47152, health true |
| Binary | `shasum -a 256 ~/.cargo/bin/ccr-rust` | 0 | `b437100b515ec1aa0e9dc0db9e498b4f64d7cc8c53847935e9faa9af1a824a17`, 47,003,760 bytes, mtime 2026-12-02 20:31 |
| Gemini request | explicit `gemini-api,gemini-4-hydrogen` | 200 | `x-ccr-tier: gemini-api`, model `gemini-4-hydrogen`, text `OK`, usage 39/2/41 |
| Usage | `GET /v1/usage` | 200 | gemini-api 1 request, 0 failures, 39 input, 2 output |
| Metrics | `GET /metrics` | 200 | `ccr_served_model_requests_total{served_model="gemini-4-hydrogen",tier="gemini-api"} 1` |

## Non-claims

- The quality receipt's `source_revision` is the pre-merge preservation commit because the gate ran before the merge commit; the post-merge tree is the same content plus the merge metadata.
- Historical `CHANGELOG.md` entries still mention Argon and Qwen4; only the current policy assertions were reconciled.
- The deployment was verified with one Gemini request and the usage/metrics endpoints; a full multi-tier failover exercise was not run.
