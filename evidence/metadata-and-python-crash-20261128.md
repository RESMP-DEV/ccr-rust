# Metadata and Python-crash repair, 2026-11-28

Parent session `01a22082-c820-74e0-bcab-d73fc56f10b4`, turn 2. Research workers:
W11 metadata trace (`20261127-215741-o78x5634`) and W12 crash census
(`20261127-215741-exj4e1j_`). Both completed and were harvested before the
parent changed anything.

## Root causes

### Missing GLM-5.4 metadata

The live catalog was the 2026-10-22 pre-cutover file. The generator's
2026-11-22 edit made `glm-5.4` the mandatory metadata donor
(`scripts/ccr_codex_catalog.py:24`, `:169-171`), but the catalog had no
glm-5.4 entry, so `ccr-catalog-sync --check` exited 1 with
`source model metadata is absent: glm-5.4` and `--apply` wrote nothing. Codex
matches a model by case-sensitive `starts_with` on the catalog slug with a
`/`-only namespace retry (`codex-rs/models-manager/src/manager.rs:1237`,
`:1255`, `:1275`), so the served id `zai,glm-5.4` matched neither the stale
`zai,glm-5.3` nor a bare `glm-5.4`, and Codex fell back to synthetic metadata
(`manager.rs:1295-1303`).

The null `served_route` and `model_identity` fields were a separate defect:
`worker.py` initialized `served_route = None` and set `model_identity = None`
for every non-Qoder engine. The catalog repair could not make them non-null.

### Python crashes and hangs

- Default consumer mismatch: `DEFAULT_CONSUMER = "ccr-workers.json"` was absent
  from the policy, so every plain `ccr-worker` launch failed in 0.012s with
  `Consumer is absent from fallback policy`.
- Qoder timeout wait: `qoder_lane.py` called an unbounded `communicate()` after
  `_stop`, so a descendant holding the pipes kept the launcher alive and its
  slot held.
- Terminal status not crash-safe: the terminal `status.json` write ran after the
  `try/finally`; SIGKILL or an uncaught exception left `outcome: running`
  forever. 128 such runs were reaped.
- Omitted-prompt stdin block: `sys.stdin.read()` blocked with zero output when
  no prompt was supplied and stdin was a terminal. `--help` itself exits 0 in
  0.04s; the reported hang was this block, not a slot wait.
- Deployment drift: the installed uv tool copy was Nov-24 and the flat
  `~/.local/share/ccr-worker` copy Oct-22, neither containing the
  mailbox/ledger/quiet work. Behavior depended on the caller's `PYTHONPATH`.

## Changes

- `ccr-rust/scripts/ccr_codex_catalog.py`: derive targets from the governed
  policy (`routes` plus each consumer's `direct_routes`) instead of a hardcoded
  list, prune entries that are no longer served, and brand the glm-5.4 target
  with its measured provenance.
- `ccr-rust/scripts/test_ccr_codex_catalog.py`: hermetic policy fixture; assert
  policy routes, direct routes, and pruning of stale entries.
- `ccr-worker-launcher/src/ccr_worker/worker.py`: default consumer
  `glm-workers.json`; terminal-stdin fail-fast; `pid` and `started_at` in the
  initial status; `--reap` marks dead launchers interrupted; served identity is
  read from the listener `Trying <route> (<provider>)` plus
  `Success on <provider>` log delta.
- `ccr-worker-launcher/src/ccr_worker/qoder_lane.py`: bounded 5s drain after a
  timeout, then close the pipes and return `timed_out`.
- `ccr-worker-launcher/tests/test_worker.py`: five regression tests.
- Live catalog `~/.codex/ccr-live-model-catalog.json`: seeded a real glm-5.4
  entry from the official model page (1M context, 128K max output,
  text/image/video/file in, text out; `docs.z.ai/guides/llm/glm-5.4`) and
  regenerated it to the 19 policy targets.
- Deployed `~/.local/share/ccr-routing/ccr_codex_catalog.py` and reinstalled
  the launcher with `uv tool install --reinstall --force`.

## Verification

- Catalog tests: 9 passed (`python -m unittest test_ccr_codex_catalog`).
- Launcher tests: 70 passed (`python -m unittest discover -s tests`).
- `ccr-catalog-sync --check`: `ok: true, changes: [], errors: []`; 19 slugs,
  all policy targets.
- Acceptance worker with the default consumer and no `--consumer` flag:
  `outcome: completed`, `served_route: zai,glm-5.4`,
  `model_identity: glm-5.4`, no `Model metadata for` line in the run, and
  `item_errors: []`.
- `ccr-worker --help` in a sanitized environment exits 0 with the mailbox and
  reap help.
- `ccr-worker --reap`: 128 stale runs marked interrupted; the `running` count is
  now 0.

## Non-claims

- The seeded glm-5.4 entry is declared from the official model page, not
  measured against a live request. Context is recorded as 1,048,576 (binary
  1M); the page says "1M".
- The Qoder bounded-drain change is covered by the existing suite, not by a new
  grandchild-holding-pipe test.
- The `ccr-primary` alias and the 990 historical policy-mismatch errors were
  inspected and left unchanged; the live alias already resolves to
  `zai,glm-5.4`, and zero mismatch errors occurred on 2026-11-28.
- CM2000 work is out of scope for this receipt; the user moved it to another
  chat.
