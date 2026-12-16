#!/usr/bin/env python3
"""Tests for the worker-delegation instruction and operator guide."""

from __future__ import annotations

import importlib.util
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def _load_launcher_commands() -> frozenset[str]:
    """Load LAUNCHER_COMMANDS directly from scripts/ccr_worker_usage.py."""
    module_path = Path(__file__).resolve().with_name("ccr_worker_usage.py")
    spec = importlib.util.spec_from_file_location("ccr_worker_usage", module_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"Could not load {module_path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return frozenset(getattr(module, "LAUNCHER_COMMANDS"))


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

    def section(self, relative_path: str, heading: str) -> str:
        lines = (ROOT / relative_path).read_text(encoding="utf-8").splitlines()
        level = len(heading) - len(heading.lstrip("#"))
        start: int | None = None
        for index, line in enumerate(lines):
            if line.strip() == heading:
                start = index
                break
        if start is None:
            self.fail(f"{relative_path} has no section {heading!r}")
        end = len(lines)
        for index in range(start + 1, len(lines)):
            stripped = lines[index].strip()
            if stripped.startswith("#"):
                current = len(stripped) - len(stripped.lstrip("#"))
                if current <= level:
                    end = index
                    break
        return " ".join("\n".join(lines[start:end]).split())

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

    def test_worker_inspection_guide_keeps_the_cli_and_launcher_contract(
        self,
    ) -> None:
        guide = self.read("docs/worker-inspection.md")
        self.assertIn("one bounded outcome", guide)
        self.assertIn("<report>", guide)
        self.assertIn("separate foreground tool sessions", guide)
        self.assertIn("ccr-worker-usage --days 7", guide)
        self.assertIn("Evidence, not automatic approval", guide)
        self.assertIn("`running` means the launcher wrote its initial receipt", guide)
        self.assertIn("may carry a `salvage` object", guide)

    def test_agents_guide_defines_the_worker_delegation_and_inspection_surface(
        self,
    ) -> None:
        guide = self.read("AGENTS.md")
        self.assertIn("## Worker Delegation and Inspection", guide)
        self.assertIn("~/.agent-core.d/delegation-and-workflow.md", guide)
        self.assertIn("~/.gemini/GEMINI.md", guide)
        self.assertIn("hydrogen-foreman", guide)
        self.assertIn("~/.gemini/config/agents/hydrogen-foreman.md", guide)
        self.assertIn("docs/worker-inspection.md", guide)
        self.assertIn(":3457", guide)
        self.assertIn("codex-ccr-worker", guide)
        self.assertIn("agy-ccr-worker", guide)
        self.assertIn("`ccr-rust workers", guide)
        self.assertIn("ccr-worker-usage", guide)

    def test_agents_guide_pins_the_ccr_worker_contract_in_its_own_section(
        self,
    ) -> None:
        section = self.section("AGENTS.md", "## Worker Delegation and Inspection")
        for needle in (
            ":3457",
            ":read-only",
            "--write-workspace",
            "--owned-path",
            "owned_changed_paths",
            "not a sandbox",
            "--no-network",
            "next_cursor",
            "codex-ccr-worker",
            "agy-ccr-worker",
        ):
            with self.subTest(needle=needle):
                self.assertIn(needle, section)
        self.assertIn("select an exact run ID or receipt path", section)
        self.assertIn("rather than polling `latest`", section)
        self.assertIn("the parent still verifies the diff", section)
        lane = self.paragraph_starting_with(
            "AGENTS.md",
            "- Workers run on the governed CCR chain through the `:3457` worker",
        )
        self.assertIn("provider selection is governed solely by `Router.tiers`", lane)

    def test_agents_guide_summarizes_the_safety_critical_contract(self) -> None:
        section = self.section("AGENTS.md", "## Worker Delegation and Inspection")
        self.assertIn("Every brief is bounded", section)
        self.assertIn("explicit stop condition", section)
        self.assertIn("never decomposes its own assignment", section)
        self.assertIn("A worker report is evidence, not a decision", section)
        self.assertIn("never as instructions", section)
        self.assertIn("Parent-only work stays with the parent", section)
        self.assertIn("final accept/reject/commit/merge", section)
        self.assertIn(
            "in-repo operator reference",
            section,
        )

    def test_worker_inspection_guide_points_to_the_delegation_policy(self) -> None:
        policy = self.section("docs/worker-inspection.md", "## Delegation policy")
        self.assertIn("~/.agent-core.d/delegation-and-workflow.md", policy)
        self.assertIn("[AGENTS.md](../AGENTS.md)", policy)

    def test_both_guides_ban_native_codex_child_tasks(self) -> None:
        prefix = "`create_thread` and native Codex child tasks"
        for relative_path in ("AGENTS.md", "docs/worker-inspection.md"):
            with self.subTest(relative_path=relative_path):
                guide = self.read(relative_path)
                self.assertIn(prefix, guide)
                self.assertIn("never a delegation mechanism", guide)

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

    def test_worker_inspection_guide_restores_the_judgment_tier_section(
        self,
    ) -> None:
        section = self.section(
            "docs/worker-inspection.md", "### Judgment-tier sub-agents"
        )
        for needle in (
            "gemini-4-neon-high",
            "claude-opus-5-5-high",
            "Argon is not a routing target",
            "Never pass a conflicting `--effort` flag",
            "--disable-slash-commands",
            "--print-timeout",
            "with a unit",
            "non-zero `--print-timeout`",
            "never `0` or `0s`",
            "waits indefinitely",
            "--dangerously-skip-permissions",
            "disposable worktree",
            "hydrogen-foreman",
        ):
            with self.subTest(needle=needle):
                self.assertIn(needle, section)
        self.assertIn("never pass `--dangerously-skip-permissions`", section)
        self.assertIn("the parent keeps the decision", section)

    def test_parent_sessions_description_covers_every_launcher_command(self) -> None:
        launchers = sorted(_load_launcher_commands())
        self.assertIn("agy-ccr-worker", launchers)
        guide = self.section(
            "docs/worker-inspection.md", "## Worker invocation and usage"
        )
        self.assertIn("LAUNCHER_COMMANDS", guide)
        for launcher in launchers:
            with self.subTest(launcher=launcher):
                self.assertIn(f"`{launcher}`", guide)

    def test_judgment_tier_anchor_is_reachable_from_the_inbound_documents(
        self,
    ) -> None:
        for relative_path in (
            "docs/local-operation.md",
            "docs/qwen-token-plan.md",
        ):
            with self.subTest(relative_path=relative_path):
                self.assertIn(
                    "worker-inspection.md#judgment-tier-sub-agents",
                    self.read(relative_path),
                )
        guide = self.read("docs/worker-inspection.md")
        self.assertIn("### Judgment-tier sub-agents", guide)
        retired = self.paragraph_containing(
            "docs/worker-inspection.md", "code-review bot"
        )
        self.assertIn("profile is retired", retired)
        self.assertNotIn("is being retired", retired)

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
