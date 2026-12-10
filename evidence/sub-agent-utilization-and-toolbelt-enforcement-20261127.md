# Sub-agent utilization collapse and toolbelt enforcement, 2026-11-27

Recorded: 2026-11-28T04:28:05Z
Agent: Codex, CCR-routed
Session: `01a22038-93b4-7b10-95a9-8431e79ce238`
Scope: diagnose why sub-agent fan-out collapsed, why a Spectrum-router turn
fabricated a "12 seconds" measurement, and why policy markup was emitted as
chat; then make delegation, local sourcing, tool discovery, and receipts
tool-enforced rather than prose-only.

## Root causes verified

1. The visible-ledger instruction was the direct cause of the XML in chat.
   `~/.agent-core.md` and `ccr-rust/AGENTS.md` both said to write a visible
   decomposition ledger with three lines before any progress-making tool. A
   model following that literally copies `<decomposition_ledger>` or the
   `Workers:`/`Parent-only:`/`Terminal budget:` block into the assistant
   message. The fix keeps the split in briefs and the project receipt, and
   says explicitly that no decomposition, ledger, plan block, policy markup,
   XML, or heading text is an output artifact.

2. Prompt distillation made the per-turn rules easy to skip. The 2026-11-26
   audit measured the core at 51,432 bytes / 23,094 input tokens, with the
   per-turn rules landing at 38.8 to 77.8 percent depth. Tags do almost no
   work at that depth. The fix moved the critical rules earlier and added
   tool enforcement instead of relying on another prose reminder.
   Evidence: `evidence/prompt-distillation-and-format-audit-20261126.md`.

3. The brief contract had a catch-22 for research. It required exact owned
   paths and an exact acceptance command even for a research brief whose job
   was to locate the evidence. The parent then explored the repository itself,
   which is the single-threaded behavior the user observed. The fix separates
   build briefs from research briefs: a research brief names one question and
   one source universe, and locating evidence inside that universe is the
   worker's job.

4. `ccr-worker-lease` silently turned a binary name after `--` into the
   prompt. Run `20261127-194834-cdfyvrci` launched with the brief
   `codex-ccr-worker`; its worker stopped and reported "no work order" in
   `build/reports/delegation-forensics/w5.txt`. The lease wrapper now strips a
   pass-through `codex-ccr-worker` or `ccr-worker` token from the argument
   list before forwarding. Live proof: `lease-fix-test2.txt` contains
   `SENTINEL-LEASE-FIX-2`, status `completed`, exit 0, run
   `20261127-195128-octdebdn`.

5. Workers backgrounded from a normal exec session died with the session and
   stayed `running` with no salvage record. Four runs at
   `20261127-193935-*` showed this state. The launcher only salvages on its
   own timeout or SIGTERM path, so a dead parent leaves no `partial.txt`.
   The durable fix is `ccr-worker-harvest`, which kills any surviving process
   for a run and reconstructs partial evidence from `events.jsonl` into
   `harvest.json`. Live kill proof: run `20261127-195222-i16t5yva` ended with
   `process_exit_code: -15`, outcome `failed`, and a salvage record containing
   a partial report and resume command.

6. GLM-5.4 model metadata is missing, so every worker logs `Model metadata for
   zai,glm-5.4 not found` and reports `served_route: null` and
   `model_identity: null`. The GLM-5.4 cutover was 2026-11-23. Evidence:
   `evidence/glm54-cutover-20261123.md` and
   `evidence/glm54-utilization-and-served-model-20261123.md`. This does not
   stop the lane, but it removes served-model proof from the receipt.

7. The "12 seconds" Spectrum-router claim was a fabrication from a turn that
   did not source local history. The campaign pattern now requires stage-one
   research workers to read local memory leaves, rollout summaries,
   `evidence/` receipts, and session rollouts before online research, and it
   forbids a parent from answering its own research questions single-threaded.
   This receipt does not re-derive the exact Spectrum turn; it records the
   corrective mechanism and the prior investigation's finding.

8. The worker lane itself was healthy during the collapse. The prior audit
   counted 953 runs in 14 days with 720 completed, and a five-second sentinel
   round trip when unsaturated. The collapse was therefore a launching,
   briefing, and sourcing failure, not a dead provider lane.

9. The Stop hook killed the turn because `agent-receipts enforce` printed its
   full diagnostic object on stdout. Codex parses Stop-hook stdout as
   `StopCommandOutputWire`, which rejects unknown fields, so a valid JSON
   diagnostic carrying `blocked`, `touched`, and `receipts` keys read as
   invalid hook output and the harness dropped the whole turn. The fix splits
   the channels: the hook form emits nothing when clear and only the accepted
   five-key block schema when blocking, while `--json` keeps the diagnostic
   object for operators. Code: `/Users/kearm/toolbelt/bin/agent-receipts:631`.

10. Receipts proved that a change happened, not that anyone delegated. The
    Stop hook could pass on a turn where the parent did every read, patch, and
    test itself, which is the single-threaded drift the user observed. The fix
    makes schema-version-2 receipts carry delegation evidence: either a real
    `worker:<run_id>` whose run directory must exist, or a
    `parent-only:<reason>` from a closed allowlist. `enforce` and `verify`
    reject a receipt with no delegation entry, an unknown worker run, or an
    open-ended reason such as "because it is faster".

## What shipped

- Policy: `~/.agent-core.md` and `ccr-rust/AGENTS.md` now define a private
  split contract, fan-out-before-explore with explicit harvest deadlines and
  kill-and-harvest, and the campaign pattern (research wide, then build).
  `<prompt_construction>` states that a tag is never an output format.
  `agent-instructions-sync` reports all parity checks passed.
- `ccr-worker-lease`: strips a pass-through worker binary name before
  forwarding, so the brief cannot be replaced by the launcher name.
- `ccr-worker-harvest`: kills a run and reconstructs partial evidence from
  its saved events.
- `ah-require-toolbelt`: a PreToolUse gate that blocks raw shell duplicating a
  cataloged tool (`curl`/`wget` downloads, `pip install`, `python -m venv`,
  recursive `grep`, `find -name`, and `launchctl` listener restarts), names
  the replacement tool, and logs a `# toolbelt-justified: <reason>` bypass.
- `ah`: `tool`, `search`, `cache-help`, and `context` subcommands. Definitions
  are retrievable by need or name; help is cached for all 128 cataloged tools.
  Session start injects a compact contract, not 20 KB of prose.
- `agent-receipts`: SQLite FTS5 receipt store with parent/child edges,
  artifact hashes, claim evidence with path checks, `verify`, session baselines, and a
  blocking `enforce` command. `supersede` replaces a stale receipt when an
  artifact changes during the same work unit, so a refreshed hash does not
  leave a false failure, and search marks superseded receipts so a stale
  record is not mistaken for a current one. The Stop hook blocks a turn whose
  changed paths lack a verified receipt. Multi-root sessions are supported.
- Hooks: `~/.codex/hooks.json` now runs the toolbelt gate on every PreToolUse,
  `agent-receipts begin --agent codex` and `ah context` on SessionStart, and
  `agent-receipts enforce` on Stop.
- Stop-hook wire schema: `agent-receipts enforce` now emits the exact Codex
  `StopCommandOutputWire` shape instead of its diagnostic object. A clear turn
  writes zero bytes; a blocked turn writes `continue`, `stopReason`,
  `decision`, `reason`, and `systemMessage`. Diagnostics moved behind `--json`.
- Prompt hygiene: removed the raw `<worker_inspection>` tag pair from the
  project guide in `ccr-rust/AGENTS.md` and replaced it with a
  `### Worker inspection commands` heading, so the guide no longer carries a
  tag that a model can copy into chat. The global core's section tags are
  intentional file structure and are unchanged.
- Delegation gate: schema-version-2 receipts must cite `worker:<run_id>` or
  `parent-only:<reason>`. The worker run directory must exist; the parent-only
  reason must be one of live-conversation, credentials, irreversible,
  live-service, harness-only, final-accept, conflict-resolution, or synthesis.
  `enforce` and `verify` both reject missing or open-ended delegation
  evidence. Version-1 receipts are grandfathered so existing sessions do not
  fail retroactively.
- Repo docs and tests: `docs/worker-inspection.md`,
  `docs/shared-fallback-policy.md`, `CHANGELOG.md`, and
  `scripts/test_worker_delegation_docs.py` now describe the private split and
  the research-brief carve-out instead of the old visible ledger.

## Verification

| Check | Command | Result |
| --- | --- | --- |
| Repo delegation docs | `python3 scripts/test_worker_delegation_docs.py` | 22 tests OK |
| Toolbelt suite | `uv run --group dev pytest -q` in `/Users/kearm/toolbelt` | 159 passed |
| Receipt store | `uv run --group dev pytest tests/test_agent_receipts.py -q` | 13 passed |
| Stop hook, clear | `agent-receipts enforce --session 01a22038-93b4-7b10-95a9-8431e79ce238 --cwd /Users/kearm/ccr-rust` | empty stdout, exit 0 |
| Stop hook, blocked | fake session `probe-stop-hook-check` through the hook form | five-key `StopCommandOutputWire`, exit 0 |
| Stop hook, sibling | `cc-ledger hook claude-code stop` with a probe payload | empty stdout, exit 0 |
| Delegation gate | v2 receipt with no `--delegation` through `enforce --json` | blocked, `no delegation evidence` |
| Delegation gate | `parent-only:because-it-is-faster` | blocked, `not in closed list` |
| Delegation gate | `worker:20261127-195222-i16t5yva` with the run on disk | passed |
| Toolbelt health | `ah doctor --probe --json` | 126/128 healthy; `sindexer-doctor` and `wan-witness` fail, unrelated |
| New tool probes | `ah doctor --probe --json` | `ah`, `agent-receipts`, `ccr-worker-harvest`, `ah-require-toolbelt` all `probe.ok: true` |
| Gate block | `echo '{"tool_input":{"cmd":"curl -o model.bin https://example.com"}}' \| ah-require-toolbelt` | exit 2 |
| Gate allow | `echo '{"tool_input":{"cmd":"curl -s http://127.0.0.1:3457/metrics"}}' \| ah-require-toolbelt` | exit 0 |
| Lease fix | `build/reports/delegation-forensics/lease-fix-test2.txt` | `SENTINEL-LEASE-FIX-2`, exit 0 |
| Kill and harvest | `build/reports/delegation-forensics/kill-test.txt.status.json` | `process_exit_code: -15`, salvage present |
| Instruction parity | `agent-instructions-sync` | all checks passed |

## Non-claims

- This does not prove sub-agent utilization is restored. It fixes the
  instruction, launch, harvest, discovery, and receipt mechanisms; adoption
  must be re-measured from new sessions.
- This does not repair the missing GLM-5.4 model metadata. `served_route` and
  `model_identity` remain null until that metadata is added.
- This does not fix the unrelated `sindexer-doctor` and `wan-witness` health
  failures.
- The gate covers a specific raw-duplicate set, not every possible hand-rolled
  implementation. Its policy table is the extension point.
- The Stop hook enforces roots registered in the session marker. A session
  that touches another repository must add it with `agent-receipts begin
  --root <path>` or create a receipt for that root manually.
- The Stop-hook fix is verified against the Codex parser and the local Stop
  chain. It does not claim other harnesses accept the same wire shape.
- The "12 seconds" finding is inherited from the prior investigation; this
  receipt does not independently re-locate that turn.
