# Strict exact-model routing, 2026-12-03

## Claim

A caller can now require the exact `provider,model` route it names and fail
instead of falling back. The opt-in is either the `x-ccr-strict-model: true`
request header, the `strict:provider,model` model prefix, or
`Router.strictDirect: true` for every explicit route on a listener. A strict
request collapses the candidate list to the resolved route; same-tier retries
and retry sweeps still retry that same model, but no other tier can answer.

This is an availability-versus-identity control, not a replacement for the
existing chain. The 2026-11-23 cutover receipt records that MiniMax remained in
the shared chain deliberately, with 58% of tier dispatches answered by MiniMax
and the result classified as a policy question rather than a defect
(`evidence/glm54-cutover-20261123.md:307-324`). The new flag lets a caller opt
out of that tradeoff per request.

## Implementation

- `src/router/strict_model.rs`: opt-in parsing, alias resolution, provider and
  nonempty-model validation, fail-closed error type, response marker.
- `src/router/selection.rs`: candidate ordering; strict mode emits one route,
  ordinary direct pins keep the rest of the chain.
- `src/router/mod.rs`: wires the resolver into `handle_messages`; strict mode
  suppresses GP reranking, sticky partitioning, and the web-search tier, and
  marks success and failure responses with `x-ccr-strict-model: true`.
- `src/config/types.rs`: adds `Router.strictDirect` (default false).
- `src/config/mod.rs`: rejects `strictDirect` combined with `ignoreDirect`.
- `tests/test_routing.rs`: in-list pin, 429 fail-closed, `strict:` prefix,
  alias resolution, no-route 400, `strictDirect`, and config-load coverage.
- `docs/configuration.md`, `docs/switching-plans.md`, `CHANGELOG.md`: operator
  contract.

## Verification

### Automated

```text
cargo fmt --all -- --check
  PASS

RUSTC_WRAPPER= cargo clippy --all-features --locked -- -D warnings
  PASS

RUSTC_WRAPPER= cargo test --all-features --locked --test test_routing strict_
  PASS: 15 passed; 0 failed

RUSTC_WRAPPER= cargo test --all-features --locked
  PASS: full suite, including test_routing (54), test_shutdown (3),
  test_stream_error_detection (6), and doc-tests (1 ignored)

RUSTC_WRAPPER= cargo install --path . --force
  PASS: release build installed; target/release/ccr-rust and
  ~/.cargo/bin/ccr-rust both sha256
  0579fcb93bb9c53001fc01bf469dae5b416e33ce3841206c5dc63d72b3a7d6cc

ccr-service-restart main --wait 5m
  PASS: pid 8788 -> 96529, idle wait 0.8s, health true
```

### Live probes on 127.0.0.1:3456

Listener PID 96529 runs `/Users/kearm/.cargo/bin/ccr-rust`; `GET /health`
returned `200 ok`. All probes used `/v1/messages` with `max_tokens: 16`.

| Probe | Status | `x-ccr-strict-model` | `x-ccr-tier` | Served `model` |
|---|---:|---|---|---|
| header strict, `zai,glm-5.4` | 200 | true | zai | `glm-5.4` |
| prefix `strict:zai,glm-5.4` | 200 | true | zai | `glm-5.4` |
| header strict, `strata-b550,qwen3.8-flash-next-coder` | 200 | true | strata-b550 | `qwen3.8-flash-next-coder-strata-ccr-fallback` |
| header strict, `local27,qwen3.8-27b-mxfp4` | 200 | true | local27 | `/Users/kearm/models/Qwen3.8-27B-MLX-GPTQ-MXFP4` |
| header strict, `zai,glm-5.4-strict-probe-nonexistent` | 503 | true | none | `strict_model_unavailable` |
| no header, same nonexistent route | 503 | none | none | `service_unavailable`, "All 1 backend tier(s) failed" |

The last two rows are the fail-closed control. The nonexistent route is not in
`Router.tiers`, so the pre-existing direct-routing path already makes it a
single candidate; the new behavior is the explicit strict error and header.
The in-list fail-closed case is covered by the mocked integration test
`strict_header_rate_limit_fails_instead_of_falling_back`, where the healthy
fallback tier receives zero hits.

### Quality matrix

`RUSTC_WRAPPER= python3 scripts/quality.py` wrote
`build/reports/quality/receipt.json` with `aggregate_passed: false`.

Passing: `format`, `shellcheck`, `clippy`, `rust-tests`, `no-default-features`,
`debug-binary`, `vendored-gp-routing`.

Failing, all tied to the already-dirty worktree rather than the strict-model
change:

- `python-format`, `python-lint`, `python-typecheck`: formatting and typing
  drift in the untracked `scripts/ccr_anomaly.py`, `scripts/ccr_crash_watch.py`,
  and their tests.
- `python-helpers`: three documentation assertions in
  `scripts/test_worker_delegation_docs.py` expecting older AGENTS.md wording.
- `rust-sloc-ratchet`: `router/streaming.rs` is 1542 nonblank lines against a
  1386 ceiling and `src/sse.rs` is 346 against 296; total is 42036 against
  41572. `router/mod.rs` is 1826, under its 1831 ceiling after moving strict
  selection into `strict_model.rs` and `selection.rs`.

## Research lanes

Five read-only workers ran before implementation:

- `20261202-181546-aifre9ss`: local evidence and prior policy decisions.
- `20261202-181551-2c6dolfg`: client request and header surface.
- `20261202-181557-ofnwdgco`: routing and fallback test map.
- `20261202-181601-2s_nttgk`: local strict-pin precedent; vendored Codex
  `allow_provider_model_fallback` defaults false.
- `20261202-181534-git_tpi3`: routing source trace; its detached final report
  was empty, so its `events.jsonl` is the retained evidence.

## Non-claims

- This does not change `Provider.modelMap` or provider canonicalization. A
  strict request for `glm-5.3` still resolves to the configured upstream
  `glm-5.4`; strictness applies to route identity, not to undoing an operator
  alias.
- This does not prove that a specific Claude Code or Codex client can set
  `x-ccr-strict-model`; the `strict:` prefix exists for clients that cannot.
- No live config was changed to set `Router.strictDirect: true`; the config
  path is covered by integration tests only.
- The Python helper and SLOC failures above are not fixed by this change.
