# Prompt distillation and format audit, 2026-11-26

Pass 2 of the instruction-stack campaign. Pass 1 is
`toolcall-failure-census-and-prompt-trim-20261126.md` (census plus targeted
corrections). This pass restructures the core by operational priority, removes
namesake XML tags, and distills the whole file under a per-rule coverage
contract. It also answers the format question with a Gemini 4 Neon cold read.

Agent: Codex on `zai,glm-5.4` through CCR. Source of truth:
`~/.agent-core.md`; generated copies via `agent-instructions-sync --sync`.

## Outcome

| Stage | Bytes | Input tokens (one-word probe) |
| --- | --- | --- |
| Campaign start | 66,117 | 26,458 |
| Pass 1 corrections | 59,216 | 24,933 |
| Restructure, 29 namesake tag pairs removed | 58,005 | not measured |
| Concurrent edit by another agent (+654) | 58,659 | 24,808 |
| **Deployed, distilled** | **51,432** | **23,094** |

- Campaign net: -14,685 bytes (-22.2%), -3,364 input tokens (-12.7%).
- This pass net: -7,227 bytes (-12.3%), -1,714 input tokens (-6.9%).
- 620 atomic rules inventoried; 613 still live in the source; 0 dropped; 7
  retired upstream by the concurrent edit.
- 201 exact code spans of 10+ characters (commands, flags, paths, IPs, model
  ids, error strings) all preserved; 0 missing.
- 30 H2 sections in the same order; 4 structural XML tag pairs remain
  (`repo_homes`, `decomposition_ledger`, `decided_defaults`, `when_to_ask`),
  down from 33 pairs; no leanctx block duplicated into the core.

## Format verdict

Neon High read the core cold, without the campaign's framing
(`build/reports/prompt-distill/neon-report.md`). Its verdict: the current
format is **not** optimal. Tags do almost no work, 74% of the stack is prose,
and 60.7% of core prose sits in 44 lines over 400 characters, so per-turn rules
land at 38.8-77.8% depth and get skipped.

Two ceilings follow, and the second one is the load-bearing finding:

1. Lossless in-place rewording bottoms out at **45,000-48,000 B (19-24%)**.
   Pushing further by paraphrase forces generalization over exact commands,
   flag traps, error strings, and config keys: behavior is deleted while the
   rule count still looks intact. This pass landed at 51,432 B, above that
   ceiling, because it restored 28 exact strings a first distillation attempt
   had dropped and absorbed a concurrent policy paragraph.
2. The remaining ~63% cut requires **externalization, not rewording**: a short
   always-injected operator contract (~22 KB) holding every hard ban, per-turn
   rule, and tripwire, plus 8 trigger-indexed on-demand reference files
   (~26.5 KB) for procedures, rationale, and flag catalogs. That is a
   `agent-instructions-sync` change with retrieval-skip risk, so it was not
   implemented here.

## Evidence

- `python3 build/reports/prompt-distill/verify_distilled.py core-distilled.md
  coverage.json ~/.agent-core.md` exited 0 with `PASS all acceptance gates`:
  size strictly below source, 30/30 headings ordered, markers first and last,
  0 code spans missing, 0 rules dropped from the live source, 8/8
  concurrent-edit sentences present, stale paragraph absent.
- Same gate re-run against the deployed `~/.agent-core.md` with the pre-swap
  backup as `old`: exit 0, PASS.
- `agent-instructions-sync --sync` exited 0 and `agent-instructions-sync`
  reported all 7 parity checks OK (codex core, codex leanctx, zcode core, qoder
  lean, qoder core A, qoder core B, claude imports).
- `python3 scripts/test_worker_delegation_docs.py` exited 0, 22 tests OK.
- Probes, both read-only one-word `codex-ccr-worker` runs on `zai,glm-5.4`:
  24,808 input tokens before (`20261126-134710-0nts6g_p`), 23,094 after
  (`20261126-135824-eskqh4_q`).
- Worker runs: rule inventory `20261126-125809-we1yn1ke`; format inventory
  `20261126-125848-rq33rlt7`; distillation
  `20261126-132304-s6g4vj5_` (thread `01a219bd-9469-7932-8922-b9f1acdbb69e`);
  restore `20261126-134609-wad19gqf`; merge `20261126-135330-q4tv8s33`. All
  three editing runs exited 65, which means a missing or malformed result
  report, not a missing artifact: every file was gated independently before
  the swap.
- Backups: `build/reports/prompt-inventory/agent-core.md.bak` (66,117) and
  `build/reports/prompt-distill/agent-core-58659.bak` (pre-swap).

## Concurrent edit handled

At 13:45:50 another agent replaced the web-browsing quota paragraph in
`~/.agent-core.md` (the Z.AI meter is a rolling 30-day account of 4000 calls,
56 used / 3944 remaining) and ran sync. The distilled file still held the
superseded "permanently unavailable" wording, so a naive swap would have
reverted that correction. The new paragraph was merged verbatim before the
swap and the gate now asserts both its presence and the stale text's absence.

## Non-claims

- A smaller prompt is not proven to be a better-behaving prompt. That needs a
  post-change window of the same census (`census.py`), which has not been run.
- JSON truncation ("EOF while parsing an object") is upstream generation, not
  prompt size, and is still unfixed. A router-side repair is the mechanism.
- The 48,000-byte brief target was not met. 51,432 bytes is the lossless
  result after restoring dropped strings and absorbing the concurrent edit;
  the delta is correctness, not slop.
- Neon's Alt 3 layer split is recommended, not implemented. It needs sync-tool
  work and a fallback for harnesses without local disk access.
- `ccr-rust/AGENTS.md` still duplicates about 8.2 KB of delegation text. It is
  dirty with another agent's work and pinned by 22 tests, so it was untouched.
- Line granularity got coarser, not finer: 50 lines now exceed 400 characters
  (was 42) because paragraphs were joined during distillation. Neon's Alt 3,
  not more reflow, is the fix for that.

## Addendum: namesake tags restored, same day

The "tags do almost no work" claim was not accepted as a basis for deletion.
Tags are the inline index and a verification surface, and they are cheap:
restoring the 29 namesake pairs costs **1,291 bytes (2.51%)** and about 323
tokens by estimate. Measured, not argued.

- Deployed prompt is now **52,723 bytes**, 33 balanced tag pairs, 30 H2
  sections in order, 0 code spans missing, 0 rules dropped from the live
  source.
- Input tokens 23,094 → **23,432** (+338) on the same one-word probe, against
  the +323 estimate.
- Gate: `verify_distilled.py core-tags-restored.md coverage.json
  ~/.agent-core.md 33 1300` → PASS; `agent-instructions-sync --sync` → all 7
  parity checks OK; `python3 scripts/test_worker_delegation_docs.py` → 22 OK.
- The one pair that could not be restored is `difficulty_is_fanout_trigger`,
  because its section was merged away in the distillation; restoring it would
  require restoring prose, which is a separate decision.
