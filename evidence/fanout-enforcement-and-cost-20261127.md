# Fan-out enforcement, worker presentation, and cost, 2026-11-27

Recorded: 2026-11-27T21:35:00Z
Agent: Codex, CCR-routed (zai,glm-5.4 parent)
Session: `01a22082-c820-74e0-bcab-d73fc56f10b4`
Scope: diagnose why large tasks skip research-then-fan-out, make it machine-enforced, price the token workload, give the worker lane a Codex-neutral surface, and bound worker results so finished agents do not bloat the parent context.

## Method

Ten read-only research lanes and two implementation lanes ran through the CCR worker launcher into `/Users/kearm/.cache/alphaheng/agent-runs/research-enforcement-20261127/` (W1-W10, I1-I2). Every number below comes from a command the lane ran; the lane report is the evidence, not this file.

## Findings

1. Compliance, 2026-11-13 to 2026-11-27: 61 root parent sessions, 448 actionable user turns. A=54 worker-first, B=1 native child only, C=235 zero delegation, D=158 worker launched only after parent-side reads. A/(A+B+C)=18.6%. By model tier: glm-5.3 0.354 (n=256), glm-5.4 0.021 (n=192); turn-0 any-worker 0.897 -> 0.571 across the 2026-11-22/23 seam. (W1)
2. Policy erosion: the visible ledger was removed deliberately because it produced XML in chat, but it was the only countable compliance instrument; `~/.agent-core.md` then said both "state the decomposition explicitly" and "never emit a decomposition", and `ledger_messages` could no longer measure compliance. (W6)
3. Injection cost: session start is about 85.5 KB / 19,500 tokens, of which AGENTS.md is 14,100. Tool descriptions are invisible at tool-choice time (names only, 889 tokens); `ah search` is AND-substring, so "image text recognition" returns zero matches. (W3)
4. Memory: policy plus memory injection is 20,328 tokens, about 75% of a TUI first turn; `codex exec` workers receive no memory block at all; the injected summary is middle-truncated and loses its own routing index. (W2)
5. Cost: workers bill on zai,glm-5.4 73.3% of the time because `glm-workers.json` was moved to that primary on 2026-11-23; a delegated research task costs $12.25 as run versus $4.86 under a distilled-worker split, a 60.3% cut. GLM-5.4 has no published per-token price; the $25/M figure is the user's hypothesis. (W5)
6. Completion: the launcher always mirrors the event stream to the parent's stdout (`worker.py:648`), no quiet flag existed; polling one launch cost a mean of 75,284 tokens against a 401-token acceptance envelope, a 99.5% saving. 132 of 3,040 run directories are stuck at `outcome:"running"` and `ccr-worker-harvest` had been used twice. (W7, W8)
7. Naming: every Codex token sits in the manifest name, filename, wrapper path, or policy prose; no description mentions Codex, and the session-start block prints names only, so the name is the sole pre-decision signal. `ah tool codex-ccr-worker` printed `name: codex-ccr-worker` and `usage: ccr-worker` in one output. (W9)
8. The OCR miss: no image-OCR tool exists in the catalog; `ocr` is Alibaba Open Code Review; nine Tier-A misleading names and eight empty descriptions were cataloged, and an uncataloged EasyOCR model cache sits in `~/.EasyOCR/model`. (W3)

## Changes

- `~/.agent-core.md`: the split is now recorded through `agent-receipts split --session --turn --workers --parent-only` in the receipt store, and the contract says it is machine-enforced by a PreToolUse gate plus the Stop gate. This removes the state-it/never-emit-it contradiction without restoring chat noise. The worker lane is named `ccr-worker` in policy prose. +511 bytes.
- Toolbelt: the manifest was renamed to `ccr-worker` in both the repo and the deployed catalog, with a contract-first description and updated dependency names; a `~/.local/bin/ccr-worker` alias was added. `ah context` now lists `ccr-worker`, `ccr-worker-lease`, and `ccr-worker-harvest`, and no longer lists `codex-ccr-worker`.
- Launcher (`ccr-worker-launcher`): `--output FILE` now selects quiet mode so stdout gets no event lines while `events.jsonl` still grows; each run writes a bounded `mailbox.json` (schema `ccr-worker/mailbox/v1`, 780-byte cap) and appends launch and terminal lines to `~/.cache/ccr-worker-runs/ledger.jsonl`.
- Delegation gate: new `toolbelt/bin/delegation-gate`, manifest, tests, and an `agent-receipts split` subcommand, wired as the fifth PreToolUse hook in `~/.codex/hooks.json`. It fail-opens when the session has no receipt marker, so non-interactive workers are never blocked.

## Verification

| Check | Command | Result |
| --- | --- | --- |
| Policy parity | `agent-instructions-sync` after `--sync` | all checks passed |
| Launcher focused tests | `uv run --frozen pytest tests/test_worker.py -q` (parent replay) | 30 passed, exit 0 |
| Launcher full suite | `uv run --frozen pytest` | 65 passed, 7 subtests |
| Launcher lint | `uv run --frozen ruff check .` | all checks passed |
| Toolbelt name surface | `ah context | rg -o 'codex-ccr-worker\|ccr-worker'` | 2 `ccr-worker`, no `codex-ccr-worker` |
| Neutral alias | `diff` of the two wrappers | only the error string differs |
| Delegation gate focused | `uv run --frozen pytest tests/test_delegation_gate.py -q` (parent replay) | 16 passed, exit 0 |
| Toolbelt full suite | `uv run pytest -q` | 188 passed |
| Gate smoke | no marker, and `--help` | exit 0 both, fail-open |
| Hook wiring | `jq '.hooks.PreToolUse[].hooks[].command'` | 5 entries, gate present |

## Non-claims

- Compliance was not re-measured after these changes; adoption must be scored from new sessions with the W1 classifier.
- The model-tier finding is observational and task-mix confounded; the paired replay (W10) is the confirmation and was still running at receipt time.
- Routing was not changed. The 2026-11-23 direction putting `glm-workers.json` on zai,glm-5.4 still stands; the measured 60.3% lever is recorded here as a decision, not applied.
- The new `ccr-worker` wrapper hangs on `--help` right now, but the original `codex-ccr-worker` wrapper hangs identically while 22 run directories exist, so the hang is environmental and is not attributed to the rename.
- GLM-5.4 model metadata is still missing, so worker receipts carry `served_route: null` and `model_identity: null`.
- Codex PreToolUse payloads carry a session id but no turn id, so per-turn split freshness depends on `--turn` or a harness-supplied turn id; a stale split record can be treated as current until a new one is recorded.
