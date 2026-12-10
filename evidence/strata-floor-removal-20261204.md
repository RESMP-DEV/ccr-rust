# Strata B550 floor removal, 2026-12-04

Agent: scoped CCR implementation worker (Codex, sandboxed). Claim: the keyed
B550 Strata Coder left the automatic shared chain to uplift the sub-agent
floor, and `local27` remains the free crawl-back. The Strata provider stays
registered but unrouted, so an explicit pin still resolves.

## Rationale

Strata is a one-in-flight FIFO server with a 16384-token context and cannot
hold the observed 77K-token worker shape. `local27` has 262144 context and
remains the free crawl-back. The resulting five-route chain is
`gemini-api,gemini-4-hydrogen`, `minimax,MiniMax-M4`, `zai,glm-5.3-flash`,
`zai,glm-5.4`, `local27,qwen3.8-27b-mxfp4`. Main, auth, and OCR keep
`zai,glm-5.4` primary; workers keep `minimax,MiniMax-M4` primary with
`zai,glm-5.3-flash` as the additional route. The policy body pin is
`69ba4874956bfe4b68f83acfcac8d04d0505fb583b4466a68437d244d3bf55ef`, and this
worker confirmed a five-route body hashes to exactly that pin before editing.

## Change

- `scripts/ccr_fallback_policy.py`: removed the Strata route from
  `MACHINE_ROUTE_CHAIN`, added the dated uplift comment, and repinned
  `MACHINE_POLICY_INTEGRITY_SHA256` to the hash above.
- `scripts/test_ccr_fallback_policy.py`: five-route tuple, GLM-5.4 chain
  index moved from `[-3]` to `[-2]`, Strata asserted absent from the chain and
  present in `MACHINE_SHARED_PROVIDERS`, and every derived `Router.tiers`
  expectation excludes Strata. The Strata provider-definition and tunnel tests
  stay in place because the provider remains registered.
- `docs/shared-fallback-policy.md`, `docs/switching-plans.md`,
  `docs/local-operation.md`: five-route chain and the dated Strata removal;
  `docs/local-operation.md` no longer lists MiniMax M3.1 Flash or Strata in
  the chain.
- `CHANGELOG.md`: Unreleased records the removal and supersedes the earlier
  six-route listing and pin in place.

## Commands and exit codes

- `python3` hash probe of the five-route policy body: exit 0, printed
  `69ba4874956bfe4b68f83acfcac8d04d0505fb583b4466a68437d244d3bf55ef`
  (matches the required pin).
- `uv run --no-project python -m unittest discover -s scripts -p
  'test_ccr_fallback_*.py'`: exit 1, `Ran 52 tests`, `FAILED (errors=10)`.
  All 10 errors are `PermissionError: [Errno 1] Operation not permitted`
  raised while `ThreadingHTTPServer` binds a `127.0.0.1` test listener in
  `setUp`; this worker sandbox denies listener binds (a direct `bind`
  probe returned the same error). The 45 `PolicyTests` cases in that run
  printed as passed.
- `uv run --no-project python -m unittest discover -s scripts -p
  'test_ccr_fallback_*.py' -k PolicyTests`: exit 0, `Ran 45 tests`, `OK`.
  This covers every policy-module test this change touched.
- `uv run --no-project ruff check scripts/ccr_fallback_policy.py
  scripts/test_ccr_fallback_policy.py`: exit 0, `All checks passed!`.

## Non-claims

- This run does not prove the exact discover command exits 0; the sandboxed
  worker cannot bind the suite's localhost listeners, so the parent must
  rerun it unsandboxed (or with listener binds allowed) for that evidence.
- No live policy JSON, deployed module, listener sync, restart, or
  served-model behavior was touched or verified; those are out of scope.
- This worker modified only the seven owned paths. The working tree also
  carries pre-existing dirty edits from other work (for example `src/` and
  other docs), which were preserved untouched.
