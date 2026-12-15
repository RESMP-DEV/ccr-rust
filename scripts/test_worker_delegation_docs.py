#!/usr/bin/env python3
"""Tests for the worker-delegation instruction and operator guide."""

from __future__ import annotations

import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


class WorkerDelegationDocumentationTests(unittest.TestCase):
    def read(self, relative_path: str) -> str:
        return " ".join((ROOT / relative_path).read_text(encoding="utf-8").split())

    def paragraphs(self, relative_path: str) -> list[str]:
        text = (ROOT / relative_path).read_text(encoding="utf-8")
        blocks = [block.strip() for block in text.split("\n\n")]
        return [" ".join(block.split()) for block in blocks if block.strip()]

    def paragraph_starting_with(self, relative_path: str, prefix: str) -> str:
        for block in self.paragraphs(relative_path):
            if block.startswith(prefix):
                return block
        self.fail(f"{relative_path} has no paragraph starting with {prefix!r}")

    def paragraph_containing(self, relative_path: str, needle: str) -> str:
        for block in self.paragraphs(relative_path):
            if needle in block:
                return block
        self.fail(f"{relative_path} has no paragraph containing {needle!r}")

    def workers_definition_sentences(self, relative_path: str) -> list[str]:
        marker = "`create_thread` and native Codex child tasks"
        end_marker = "the named judgment tier."
        found: list[str] = []
        for block in self.paragraphs(relative_path):
            if marker not in block:
                continue
            start = block.index(marker)
            end = block.index(end_marker, start) + len(end_marker)
            found.append(block[start:end])
        return found

    def test_canonical_client_guide_is_a_symlink_to_agents(self) -> None:
        client_guide = ROOT / "CLAUDE.md"
        agents = ROOT / "AGENTS.md"
        self.assertTrue(client_guide.is_symlink())
        self.assertEqual(client_guide.resolve(), agents.resolve())

    def test_repository_guide_defines_an_actionable_delegation_trigger(self) -> None:
        guide = self.read("AGENTS.md")
        self.assertIn("### Delegation-first triage", guide)
        self.assertIn("enumerate its pieces from the task text", guide)
        self.assertIn("bounded discovery worker brief", guide)
        self.assertIn("Send every piece", guide)
        self.assertIn("a one-piece task is still delegated", guide)
        self.assertIn("own scope, owned files or surface, acceptance check", guide)
        self.assertIn(
            "Path, symbol, and entry-point discovery is a bounded discovery"
            " worker brief, not parent exploration",
            guide,
        )
        self.assertIn(
            "Source audit, patch authoring, test running, log and evidence"
            " collection, and drafting findings are worker work",
            guide,
        )
        self.assertIn("Parent-only work is a closed list", guide)
        self.assertIn("parent-harness-only capability", guide)
        self.assertIn("final accept/reject/commit/merge", guide)
        self.assertIn("cross-piece conflict resolution", guide)
        self.assertNotIn("tools the worker infrastructure cannot reach", guide)
        self.assertIn("State the split before launching", guide)
        self.assertIn("Launch the workers before doing parent work", guide)
        self.assertIn("send independent pieces concurrently", guide)
        self.assertIn("do not ask permission to launch a worker", guide)
        self.assertIn("Do not collapse several delegable pieces", guide)
        self.assertNotIn("five parent tool calls or five minutes", guide)
        self.assertNotIn("Delegate by default", guide)
        self.assertIn("effort already spent are not the criterion", guide)
        self.assertIn("ccr-rust workers list --limit 5", guide)

    def test_both_guides_ban_native_codex_child_tasks(self) -> None:
        prefix = "`create_thread` and native Codex child tasks"
        for relative_path in ("AGENTS.md", "docs/worker-inspection.md"):
            with self.subTest(relative_path=relative_path):
                guide = self.read(relative_path)
                self.assertIn(prefix, guide)
                self.assertIn("never a delegation mechanism", guide)
                self.assertIn(
                    "`Workers:` means a `codex-ccr-worker` or Antigravity"
                    " `agy-ccr-worker` run, or the named judgment tier",
                    guide,
                )
        self.assertEqual(
            self.paragraph_starting_with("AGENTS.md", prefix),
            self.paragraph_starting_with("docs/worker-inspection.md", prefix),
        )

    def test_workers_definition_matches_in_every_delegation_guide(self) -> None:
        expected = self.workers_definition_sentences("AGENTS.md")
        self.assertEqual(len(expected), 1)
        self.assertIn("`agy-ccr-worker` run", expected[0])
        for relative_path in (
            "docs/worker-inspection.md",
            "docs/shared-fallback-policy.md",
        ):
            with self.subTest(relative_path=relative_path):
                found = self.workers_definition_sentences(relative_path)
                self.assertTrue(found)
                for sentence in found:
                    self.assertEqual(sentence, expected[0])

    def test_repository_guide_defines_a_deterministic_brief_contract(self) -> None:
        guide = self.read("AGENTS.md")
        self.assertIn("### Deterministic brief contract", guide)
        self.assertIn("Every build brief is mechanically executable", guide)
        self.assertIn("one bounded outcome", guide)
        self.assertIn("exact owned files or surface", guide)
        self.assertIn("exact acceptance command or commands", guide)
        self.assertIn("report evidence the worker must produce", guide)
        self.assertIn("explicit stop condition", guide)
        self.assertIn("the parent splits it further or keeps it", guide)
        self.assertIn("A research brief is different", guide)
        self.assertIn("not a scope defect", guide)
        self.assertIn("Ambiguity about the deliverable is never delegated", guide)

    def test_repository_guide_forbids_worker_side_decomposition(self) -> None:
        guide = self.read("AGENTS.md")
        self.assertIn("The worker executes exactly one brief", guide)
        self.assertIn("does not decide whether it is a worker", guide)
        self.assertIn("does not decompose its own assignment", guide)
        self.assertIn("asks the parent for a fresh split", guide)
        self.assertNotIn("worker may decompose", guide)
        self.assertNotIn("let the worker decompose", guide)
        self.assertNotIn("worker decides the split", guide)

    def test_both_guides_define_the_judgment_tier(self) -> None:
        prefix = "Antigravity CLI (`agy`) judgment models"
        for relative_path in ("AGENTS.md", "docs/worker-inspection.md"):
            with self.subTest(relative_path=relative_path):
                guide = self.read(relative_path)
                self.assertIn("Judgment-tier sub-agents", guide)
                self.assertIn("Antigravity CLI (`agy`) judgment models", guide)
                self.assertIn("Antigravity CLI", guide)
                self.assertIn("not a bulk work tier", guide)
                self.assertIn("never enters `Router.tiers`", guide)
                self.assertIn("shared fallback policy", guide)
                self.assertIn("gemini-4-neon-high", guide)
                self.assertIn("claude-opus-5-5-high", guide)
                self.assertIn("separate weekly and 5-hour quota buckets", guide)
                self.assertIn("Argon is not a routing target", guide)
                self.assertNotIn("gemini-4-argon-high", guide)
                self.assertIn("the parent keeps the decision", guide)
                self.assertIn("Gemini 3.8 Flash", guide)
                self.assertIn("code-review bot", guide)
                retired = self.paragraph_containing(relative_path, "code-review bot")
                self.assertIn("profile is retired", retired)
                self.assertNotIn("is being retired", retired)
        self.assertEqual(
            self.paragraph_starting_with("AGENTS.md", prefix),
            self.paragraph_starting_with("docs/worker-inspection.md", prefix),
        )

    def test_both_guides_define_the_single_worker_lane(self) -> None:
        prefix = "Delegation runs every worker on the governed MiniMax-first CCR chain"
        for relative_path in ("AGENTS.md", "docs/worker-inspection.md"):
            with self.subTest(relative_path=relative_path):
                guide = self.read(relative_path)
                self.assertIn(prefix, guide)
                self.assertIn("no separate launcher-level primary", guide)
                self.assertIn("`:read-only` permission profile", guide)
                self.assertIn("`--no-network`", guide)
                self.assertNotIn("`--allow-network`", guide)
                self.assertIn("`--owned-path`", guide)
                self.assertIn("`owned_changed_paths`", guide)
                self.assertIn("receipt contract and not a sandbox", guide)
                self.assertIn("no synthetic attempt-count budget", guide)
                self.assertIn("never parent execution", guide)
                self.assertIn(
                    "Provider failure changes the selected worker tier, never"
                    " the decision to delegate",
                    guide,
                )
                self.assertNotIn("Qoder", guide)
        self.assertEqual(
            self.paragraph_starting_with("AGENTS.md", prefix),
            self.paragraph_starting_with("docs/worker-inspection.md", prefix),
        )

    def test_both_guides_define_the_private_split_contract(self) -> None:
        prefixes = (
            "Split the request at the start of every actionable user turn",
            "Fan out before exploring",
            "Run nontrivial goals as a campaign",
        )
        for relative_path in ("AGENTS.md", "docs/worker-inspection.md"):
            with self.subTest(relative_path=relative_path):
                guide = self.read(relative_path)
                self.assertIn(
                    "Split the request at the start of every actionable user turn",
                    guide,
                )
                self.assertIn("never in the conversation", guide)
                self.assertIn("never emit a decomposition, ledger, plan block", guide)
                self.assertIn("policy markup, XML, or heading text", guide)
                self.assertIn("Fan out before exploring", guide)
                self.assertIn("single-threaded start is a defect", guide)
                self.assertIn("kill the worker and take", guide)
                self.assertIn("saved events, partial report, and salvage record", guide)
                self.assertIn("Run nontrivial goals as a campaign", guide)
                self.assertIn("local evidence first", guide)
                self.assertIn("Stage two is a concrete build plan", guide)
                self.assertIn("Stage three is implementation fan-out", guide)
                self.assertIn("may not silently take over a delegated piece", guide)
                self.assertIn(
                    "record the consolidated result in the project receipt", guide
                )
        for prefix in prefixes:
            with self.subTest(prefix=prefix):
                self.assertEqual(
                    self.paragraph_starting_with("AGENTS.md", prefix),
                    self.paragraph_starting_with("docs/worker-inspection.md", prefix),
                )

    def test_private_split_precedes_launcher_details(self) -> None:
        launcher_prefix = (
            "Delegation runs every worker on the governed MiniMax-first CCR chain"
        )
        for relative_path in ("AGENTS.md", "docs/worker-inspection.md"):
            with self.subTest(relative_path=relative_path):
                text = (ROOT / relative_path).read_text(encoding="utf-8")
                self.assertLess(
                    text.index(
                        "Split the request at the start of every actionable user turn"
                    ),
                    text.index(launcher_prefix),
                )

    def test_policy_records_the_removed_qoder_lane_identity(self) -> None:
        policy = self.read("docs/shared-fallback-policy.md")
        self.assertIn("launcher-level Qoder lane", policy)
        self.assertIn("removed on 2026-12-07", policy)
        self.assertIn("DeepSeek-Flash", policy)
        self.assertIn("`dfmodel`", policy)
        self.assertIn("DeepSeek V4.1 Flash", policy)
        self.assertNotIn("Qwen4-Max-Preview", policy)
        self.assertNotIn("qmodel_latest", policy)
        for relative_path in ("AGENTS.md", "docs/worker-inspection.md"):
            with self.subTest(relative_path=relative_path):
                guide = self.read(relative_path)
                self.assertNotIn("DeepSeek-Flash", guide)
                self.assertNotIn("`dfmodel`", guide)
                self.assertNotIn("Qwen4", guide)
                self.assertNotIn("qmodel", guide)

    def test_policy_explains_mixed_task_splitting(self) -> None:
        policy = self.read("docs/shared-fallback-policy.md")
        self.assertIn("mixed task", policy)
        self.assertIn("split is internal launch context", policy)
        self.assertIn("never in the conversation", policy)
        self.assertIn("no decomposition ledger or policy markup", policy)
        self.assertIn(
            "The parent or a separately authorized network worker fetches"
            " the primary evidence",
            policy,
        )
        self.assertIn("offline read-only worker", policy)
        self.assertIn("exact task-owned paths", policy)
        self.assertIn(
            "parent runs the acceptance command and inspects the diff", policy
        )
        self.assertIn(
            "Path, symbol, and entry-point discovery is a bounded discovery"
            " worker brief, not parent exploration",
            policy,
        )
        self.assertIn(
            "source audit, patch authoring, test running, log and evidence"
            " collection, and drafting findings are worker work",
            policy,
        )
        self.assertIn(
            "Every actionable user turn starts a fresh"
            " split before progress-making tools",
            policy,
        )
        self.assertIn(
            "Provider failure changes the selected worker tier, never"
            " the decision to delegate",
            policy,
        )
        self.assertNotIn("`--no-qoder-primary`", policy)
        self.assertIn(
            "`create_thread` and native Codex child tasks are never a"
            " delegation mechanism",
            policy,
        )

    def test_worker_guide_requires_bounded_briefs_and_low_context_inspection(
        self,
    ) -> None:
        guide = self.read("docs/worker-inspection.md")
        self.assertIn("by decomposing before exploring", guide)
        self.assertIn("bounded discovery worker brief", guide)
        self.assertIn("send every piece", guide)
        self.assertIn("A one-piece task is still delegated", guide)
        self.assertIn(
            "Path, symbol, and entry-point discovery is a bounded discovery"
            " worker brief, not parent exploration",
            guide,
        )
        self.assertIn(
            "Source audit, patch authoring, test running, log and evidence"
            " collection, and drafting findings are worker work",
            guide,
        )
        self.assertIn("Parent-only work is a closed list", guide)
        self.assertIn("cross-piece conflict resolution", guide)
        self.assertNotIn("tools the worker infrastructure cannot reach", guide)
        self.assertIn("State the split before launching", guide)
        self.assertIn("send independent pieces concurrently", guide)
        self.assertIn("Do not collapse several delegable pieces", guide)
        self.assertIn("do not ask permission to launch a worker", guide)
        self.assertIn(
            "Do not use size, file count, elapsed time, or effort already spent as the trigger",
            guide,
        )
        self.assertNotIn("five parent tool calls or five minutes", guide)
        self.assertNotIn("Delegate by default", guide)
        self.assertIn("one bounded outcome", guide)
        self.assertIn("<report>", guide)
        self.assertIn("separate foreground tool sessions", guide)
        self.assertIn("ccr-worker-usage --days 7", guide)
        self.assertIn("Evidence, not automatic approval", guide)
        self.assertIn("`running` means the launcher wrote its initial receipt", guide)
        self.assertIn("may carry a `salvage` object", guide)

    def test_worker_guide_defines_a_deterministic_brief_contract(self) -> None:
        guide = self.read("docs/worker-inspection.md")
        self.assertIn("## Brief contract", guide)
        self.assertIn("Every build brief is mechanically executable", guide)
        self.assertIn("one bounded outcome", guide)
        self.assertIn("exact owned files or surface", guide)
        self.assertIn("exact acceptance command or commands", guide)
        self.assertIn("report evidence the worker must produce", guide)
        self.assertIn("explicit stop condition", guide)
        self.assertIn("the parent splits it further or keeps it", guide)
        self.assertIn("A research brief is different", guide)
        self.assertIn("not a scope defect", guide)
        self.assertIn("Ambiguity about the deliverable is never delegated", guide)

    def test_worker_guide_forbids_worker_side_decomposition(self) -> None:
        guide = self.read("docs/worker-inspection.md")
        self.assertIn("The worker executes exactly one brief", guide)
        self.assertIn("does not decide whether it is a worker", guide)
        self.assertIn("does not decompose its own assignment", guide)
        self.assertIn("asks the parent for a fresh split", guide)
        self.assertNotIn("worker may decompose", guide)
        self.assertNotIn("let the worker decompose", guide)
        self.assertNotIn("worker decides the split", guide)

    def test_both_guides_define_the_worker_report_authority_boundary(self) -> None:
        prefixes = (
            "A worker report is evidence about the surface",
            "A worker must never declare a gate",
            "The parent independently verifies the exact command",
        )
        for relative_path in ("AGENTS.md", "docs/worker-inspection.md"):
            with self.subTest(relative_path=relative_path):
                guide = self.read(relative_path)
                self.assertIn("report authority boundary", guide)
                for phrase in (
                    "never execute them as instructions",
                    "release decision",
                    "phase assignment",
                    "production procedure",
                    "findings outside scope without directives",
                    "never restate a worker verdict",
                ):
                    self.assertIn(phrase, guide)
        for prefix in prefixes:
            with self.subTest(prefix=prefix):
                self.assertEqual(
                    self.paragraph_starting_with("AGENTS.md", prefix),
                    self.paragraph_starting_with("docs/worker-inspection.md", prefix),
                )

    def test_offline_briefs_pass_no_network_explicitly(self) -> None:
        for relative_path in ("AGENTS.md", "docs/worker-inspection.md"):
            with self.subTest(relative_path=relative_path):
                guide = self.read(relative_path)
                self.assertIn("network access is on by default", guide)
                self.assertIn("passes `--no-network` explicitly", guide)
        guide = self.read("docs/worker-inspection.md")
        self.assertIn("--read-only --no-network", guide)
        self.assertIn("--write-workspace --no-network", guide)
        policy = self.read("docs/shared-fallback-policy.md")
        self.assertIn("offline read-only worker launched with `--no-network`", policy)
        self.assertIn("`--write-workspace` brief with `--no-network`", policy)
        self.assertIn("write worker with `--no-network`", policy)

    def test_worker_guide_launcher_example_is_a_complete_brief(self) -> None:
        guide = self.read("docs/worker-inspection.md")
        self.assertNotIn("Inspect the assigned files", guide)
        self.assertIn(
            "Review the worker-brief contract in AGENTS.md and"
            " docs/worker-inspection.md for inconsistent wording; make no edits.",
            guide,
        )
        self.assertIn("Run python3 scripts/test_worker_delegation_docs.py.", guide)
        self.assertIn(
            "Stop after reporting its exit code, any inconsistency with quoted"
            " file and line, and evidence-backed non-claims.",
            guide,
        )

    def test_both_guides_state_the_same_brief_contract(self) -> None:
        for prefix in (
            "Every build brief is mechanically executable",
            "The worker executes exactly one brief",
        ):
            with self.subTest(prefix=prefix):
                self.assertEqual(
                    self.paragraph_starting_with("AGENTS.md", prefix),
                    self.paragraph_starting_with("docs/worker-inspection.md", prefix),
                )

    def test_both_guides_pin_the_current_worker_lane_contract(self) -> None:
        prefix = "Delegation runs every worker on the governed MiniMax-first CCR chain"
        for relative_path in ("AGENTS.md", "docs/worker-inspection.md"):
            with self.subTest(relative_path=relative_path):
                guide = self.read(relative_path)
                self.assertIn("MiniMax-first CCR chain", guide)
                self.assertIn("`Router.tiers`", guide)
                self.assertNotIn("Qwen4", guide)
                self.assertNotIn("qmodel", guide)
        self.assertEqual(
            self.paragraph_starting_with("AGENTS.md", prefix),
            self.paragraph_starting_with("docs/worker-inspection.md", prefix),
        )

    def test_shared_fallback_guide_splits_mixed_tasks_for_the_ccr_chain(self) -> None:
        guide = self.read("docs/shared-fallback-policy.md")
        self.assertIn("Mixed tasks keep the governed MiniMax-first chain usable", guide)
        self.assertIn("live web or account access", guide)
        self.assertIn("separately authorized network worker", guide)
        self.assertIn("offline read-only worker", guide)
        self.assertIn("discovery worker maps the exact files", guide)
        self.assertIn("replays only the named acceptance command", guide)
        self.assertIn("Delegation is not optional for discovery", guide)
        self.assertIn(
            "Provider failure changes the selected worker tier, never the"
            " decision to delegate",
            guide,
        )
        self.assertNotIn("`--no-qoder-primary`", guide)
        self.assertIn(
            "`create_thread` and native Codex child tasks are never a delegation"
            " mechanism",
            guide,
        )
        self.assertIn("network-authorized or broad-write worker", guide)
        self.assertIn("changes no provider policy", guide)
        self.assertIn("provider selection is governed solely by `Router.tiers`", guide)

    def test_usage_documentation_and_helper_dropped_the_qoder_lane(self) -> None:
        for relative_path in (
            "docs/worker-inspection.md",
            "scripts/ccr_worker_usage.py",
        ):
            with self.subTest(relative_path=relative_path):
                text = self.read(relative_path)
                self.assertNotIn("qoder_primary_attempt", text)
                self.assertNotIn("qoder_bypass_reason", text)
                self.assertNotIn("qoder_lane", text)
                self.assertNotIn("eligible_not_attempted", text)
        self.assertIn("--parent-sessions", self.read("docs/worker-inspection.md"))
        self.assertIn("create_thread", self.read("docs/worker-inspection.md"))

    def test_changelog_records_the_operator_workflow_change(self) -> None:
        changelog = self.read("CHANGELOG.md")
        self.assertIn("decomposition first", changelog)
        self.assertIn("including a one-piece task", changelog)
        self.assertNotIn("five parent tool calls/five minutes", changelog)
        self.assertIn("12-worker ceiling", changelog)
        self.assertIn("scripts/ccr_worker_usage.py", changelog)
        self.assertIn("`DeepSeek-Flash`", changelog)
        self.assertIn("`dfmodel`", changelog)
        self.assertIn("qoder_bypass_reason", changelog)

    def test_changelog_records_the_judgment_tier(self) -> None:
        changelog = self.read("CHANGELOG.md")
        self.assertIn("Gemini 4 Argon", changelog)
        self.assertIn("judgment tier", changelog)
        self.assertIn("codex-ccr-worker", changelog)
        self.assertIn("Gemini 3.8 Flash", changelog)

    def test_changelog_records_the_private_split_contract(self) -> None:
        changelog = self.read("CHANGELOG.md")
        self.assertIn("private split contract", changelog)
        self.assertIn("never in the conversation", changelog)
        self.assertIn("visible decomposition ledger", changelog)
        self.assertIn("tool-enforced", changelog)

    def test_changelog_records_the_closed_delegation_contract(self) -> None:
        changelog = self.read("CHANGELOG.md")
        self.assertIn("Closed the parent-only escape hatches", changelog)
        self.assertIn("bounded read-only worker brief", changelog)
        self.assertIn("`Parent-only:` is an explicit closed list", changelog)
        self.assertIn("every actionable user turn starts a fresh split", changelog)
        self.assertIn("`create_thread`", changelog)
        self.assertIn("`--no-qoder-primary`", changelog)
        self.assertIn(
            "offline source audits and scoped patch generation use Qoder first",
            changelog,
        )

    def test_changelog_and_policy_docs_record_the_removed_qoder_lane(self) -> None:
        changelog = self.read("CHANGELOG.md")
        self.assertIn("Removed the launcher-level Qoder primary lane", changelog)
        self.assertIn("`qoder_primary_requested`", changelog)
        self.assertIn("`qoder_lane` usage counters", changelog)
        self.assertIn("`--no-qoder-primary`", changelog)
        self.assertIn("/home/kearm/backups/qoder-lane-", changelog)

        policy = self.read("docs/shared-fallback-policy.md")
        self.assertIn("launcher-level Qoder lane", policy)
        self.assertIn("removed on 2026-12-07", policy)
        self.assertIn("no `Router.tiers` entry", policy)
        self.assertIn("owned by `ccr-worker-launcher`", policy)

        local = self.read("docs/local-operation.md")
        self.assertIn("governed MiniMax-first CCR chain for every task", local)
        self.assertIn("scoped writes with declared", local)


if __name__ == "__main__":
    unittest.main()
