import copy
import json
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest import mock

import ccr_codex_catalog as catalog


class CodexCatalogTests(unittest.TestCase):
    def setUp(self) -> None:
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.path = self.root / "catalog.json"
        self.policy: dict[str, Any] = {
            "version": 1,
            "routes": [
                "zai,glm-5.4",
                "minimax,MiniMax-M3.1-Flash",
                "deepseek,deepseek-flash",
            ],
            "consumers": {
                "config.json": {"direct_routes": ["holo4,holo4-35b-a3b"]},
                "workers.json": {
                    "direct_routes": ["sensenova-vision,sensenova-6.8-flash-lite"]
                },
            },
        }
        self.source: dict[str, Any] = {
            "slug": "glm-5.4",
            "id": "glm-5.4",
            "model": "glm-5.4",
            "displayName": "GLM 5.4",
            "display_name": "GLM 5.4",
            "description": "source",
            "base_instructions": (
                "Standing orders remain in force across cycles; when results are "
                "pending from an external system, poll on a bounded sleep and "
                "continue rather than returning control to the user. Keep this."
            ),
            "context_window": 1048576,
            "input_modalities": ["text", "image"],
            "supports_parallel_tool_calls": True,
        }
        self.write_catalog([self.source])

    def write_catalog(self, models: list[object]) -> None:
        self.path.write_text(json.dumps({"models": models}))

    def test_sync_adds_routes_and_removes_retired_entries(self) -> None:
        retired = [
            {**self.source, "slug": slug, "id": slug} for slug in catalog.RETIRED_SLUGS
        ]
        stale = {
            **self.source,
            "slug": "qwen,qwen3.8-flash",
            "id": "qwen,qwen3.8-flash",
            "model": "qwen,qwen3.8-flash",
        }
        self.write_catalog([self.source, *retired, stale])
        result = catalog.catalog_sync(
            self.path,
            apply=True,
            snapshot_root=self.root / "snapshots",
            take_snapshot=False,
            policy=self.policy,
        )
        document = json.loads(self.path.read_text())
        slugs = [entry["slug"] for entry in document["models"]]
        self.assertIn("ccr-primary", slugs)
        self.assertIn("glm-5.4", slugs)
        self.assertIn("zai,glm-5.4", slugs)
        self.assertIn("minimax,MiniMax-M3.1-Flash", slugs)
        self.assertIn("MiniMax-M3.1-Flash", slugs)
        self.assertIn("deepseek,deepseek-flash", slugs)
        self.assertIn("deepseek-flash", slugs)
        self.assertIn("holo4,holo4-35b-a3b", slugs)
        self.assertIn("sensenova-vision,sensenova-6.8-flash-lite", slugs)
        # Retired checkpoints are no longer served by the policy and must not
        # be re-added by a stale hardcoded target list.
        self.assertNotIn("qwen,qwen3.8-flash", slugs)
        self.assertNotIn("qwen,deepseek-v4.1-flash", slugs)
        # 2026-11-23: GLM-5.4 supersedes GLM-5.3 and GLM-5.3 Flash, so their
        # slugs are retired rather than advertised as routes.
        self.assertNotIn("glm-5.3", slugs)
        self.assertNotIn("zai,glm-5.3", slugs)
        self.assertNotIn("glm-5.3-flash", slugs)
        self.assertNotIn("zai,glm-5.3-flash", slugs)
        self.assertNotIn("glm-5.3-flashx", slugs)
        self.assertNotIn("MiniMax-M3.1-Flash-Preview", slugs)
        self.assertNotIn("minimax,MiniMax-M3.1-Flash-Preview", slugs)
        self.assertTrue(result["ok"])

    def test_strata_slugs_declare_their_measured_1m_profile(self) -> None:
        # The Strata Qwen4-35B server advertises the model's native
        # 1,048,576-token context with a 99 percent usable margin and no Codex
        # freeform patch tool. The cloned donor would publish the same window
        # with no margin and a freeform tool the server does not have.
        self.source.update(
            {
                "effective_context_window_percent": 95,
                "apply_patch_tool_type": "freeform",
                "experimental_supported_tools": ["send_user_message_async"],
            }
        )
        self.write_catalog([self.source])
        self.policy["routes"].append("strata-b550,qwen4-35b-a3b-strata")
        result = catalog.catalog_sync(
            self.path, apply=True, take_snapshot=False, policy=self.policy
        )
        document = json.loads(self.path.read_text())
        entries = {entry["slug"]: entry for entry in document["models"]}
        self.assertTrue(result["ok"])
        for slug in ("strata-b550,qwen4-35b-a3b-strata", "qwen4-35b-a3b-strata"):
            self.assertIn(slug, entries)
            entry = entries[slug]
            self.assertEqual(entry["context_window"], 1048576)
            self.assertEqual(entry["max_context_window"], 1048576)
            self.assertEqual(entry["effective_context_window_percent"], 99)
            self.assertIsNone(entry["apply_patch_tool_type"])
            self.assertIsNone(entry["multi_agent_version"])
            self.assertEqual(entry["experimental_supported_tools"], [])
        # Every other slug keeps the donor profile untouched.
        for slug in ("zai,glm-5.4", "glm-5.4"):
            with self.subTest(slug=slug):
                self.assertEqual(entries[slug]["context_window"], 1048576)
                self.assertEqual(entries[slug]["effective_context_window_percent"], 95)
                self.assertEqual(entries[slug]["apply_patch_tool_type"], "freeform")
                self.assertEqual(
                    entries[slug]["experimental_supported_tools"],
                    ["send_user_message_async"],
                )
                self.assertNotIn("multi_agent_version", entries[slug])

    def test_minimax_slugs_declare_their_measured_204800_context_window(self) -> None:
        # MiniMax rejects a prompt sized against the glm-5.4 donor's 1M window
        # with HTTP 400, so these served slugs override only the measured
        # 204,800-token context window.
        self.write_catalog([self.source])
        self.policy["routes"].extend(
            ["minimax,MiniMax-M3.1-Flash", "minimax,MiniMax-M4"]
        )
        result = catalog.catalog_sync(
            self.path, apply=True, take_snapshot=False, policy=self.policy
        )
        document = json.loads(self.path.read_text())
        entries = {entry["slug"]: entry for entry in document["models"]}
        self.assertTrue(result["ok"])
        for slug in ("minimax,MiniMax-M3.1-Flash", "minimax,MiniMax-M4"):
            self.assertIn(slug, entries)
            self.assertEqual(entries[slug]["context_window"], 204800)
        # The bare MiniMax aliases also get the measured window.
        self.assertEqual(entries["MiniMax-M3.1-Flash"]["context_window"], 204800)
        self.assertEqual(entries["MiniMax-M4"]["context_window"], 204800)

    def test_check_reports_drift_without_writing(self) -> None:
        before = self.path.read_text()
        result = catalog.catalog_sync(self.path, apply=False, policy=self.policy)
        after = self.path.read_text()
        self.assertFalse(result["ok"])
        self.assertTrue(result["changes"])
        self.assertEqual(before, after)

    def test_second_run_is_stable(self) -> None:
        first = catalog.catalog_sync(
            self.path, apply=True, take_snapshot=False, policy=self.policy
        )
        second = catalog.catalog_sync(self.path, apply=False, policy=self.policy)
        self.assertTrue(first["ok"])
        self.assertTrue(second["ok"])
        self.assertEqual(second["changes"], [])

    def test_glm_source_reasoning_metadata_uses_provider_native_labels(self) -> None:
        self.source.update(
            {
                "defaultReasoningEffort": "xhigh",
                "default_reasoning_effort": "xhigh",
                "supported_reasoning_efforts": ["low", "high", "xhigh", "max"],
            }
        )
        self.write_catalog([self.source])

        result = catalog.catalog_sync(
            self.path, apply=True, take_snapshot=False, policy=self.policy
        )
        document = json.loads(self.path.read_text())
        source = next(
            entry
            for entry in document["models"]
            if entry["slug"] == catalog.SOURCE_SLUG
        )
        self.assertTrue(result["ok"])
        self.assertEqual(source["defaultReasoningEffort"], "max")
        self.assertEqual(source["default_reasoning_effort"], "max")
        self.assertEqual(source["default_reasoning_level"], "max")
        self.assertEqual(
            source["supported_reasoning_efforts"],
            ["low", "high", "max"],
        )
        self.assertEqual(
            source["supported_reasoning_levels"],
            [
                {"effort": "low", "description": "low reasoning"},
                {"effort": "high", "description": "high reasoning"},
                {"effort": "max", "description": "max reasoning"},
            ],
        )

    def test_normalize_source_base_instructions_scrubs_polling_and_adds_rules(
        self,
    ) -> None:
        source = {
            "base_instructions": (
                "Standing orders remain in force across cycles; when results are "
                "pending from an external system, poll on a bounded sleep and "
                "continue rather than returning control to the user. Keep this."
            )
        }

        self.assertTrue(catalog.normalize_source_base_instructions(source))

        instructions = source["base_instructions"]
        self.assertNotIn("poll", instructions.lower())
        self.assertIn("Standing orders remain in force across cycles.", instructions)
        self.assertIn("Keep this.", instructions)
        self.assertIn("Event-driven waiting:", instructions)
        self.assertIn("Parallel batching:", instructions)
        self.assertIn("Anti-redundancy and no-spiral rules:", instructions)

    def test_normalize_source_base_instructions_is_idempotent(self) -> None:
        source = {
            "base_instructions": (
                "When results are pending from an external system, poll on a "
                "bounded sleep and continue rather than returning control."
            )
        }

        self.assertTrue(catalog.normalize_source_base_instructions(source))
        first = source["base_instructions"]
        self.assertFalse(catalog.normalize_source_base_instructions(source))

        self.assertEqual(source["base_instructions"], first)
        self.assertEqual(
            first.count(catalog.BASE_INSTRUCTIONS_RULES_MARKER),
            1,
        )

    def test_normalize_source_base_instructions_adds_rules_when_missing(
        self,
    ) -> None:
        source: dict[str, Any] = {}

        self.assertTrue(catalog.normalize_source_base_instructions(source))

        self.assertEqual(
            source["base_instructions"],
            catalog.BASE_INSTRUCTIONS_OPERATIONAL_RULES,
        )

    def test_sync_normalizes_base_instructions_across_derived_entries(
        self,
    ) -> None:
        result = catalog.catalog_sync(
            self.path,
            apply=True,
            take_snapshot=False,
            policy=self.policy,
        )
        document = json.loads(self.path.read_text())

        self.assertTrue(result["ok"])
        self.assertIn(
            {"action": "normalize", "slug": catalog.SOURCE_SLUG},
            result["changes"],
        )
        for entry in document["models"]:
            with self.subTest(slug=entry["slug"]):
                instructions = entry["base_instructions"].lower()
                self.assertNotIn("poll", instructions)
                self.assertIn("event-driven waiting:", instructions)
                self.assertIn("parallel batching:", instructions)
                self.assertIn("anti-redundancy and no-spiral rules:", instructions)

    def test_apply_with_no_changes_neither_snapshots_nor_writes(self) -> None:
        catalog.catalog_sync(
            self.path, apply=True, take_snapshot=False, policy=self.policy
        )
        with (
            mock.patch("ccr_codex_catalog.write_catalog") as write,
            mock.patch("ccr_codex_catalog.take_pre_write_snapshot") as snapshot,
        ):
            result = catalog.catalog_sync(self.path, apply=True, policy=self.policy)
        self.assertTrue(result["ok"])
        self.assertEqual(result["changes"], [])
        self.assertFalse(write.called)
        self.assertFalse(snapshot.called)

    def test_missing_source_is_an_error(self) -> None:
        self.write_catalog([])
        result = catalog.catalog_sync(
            self.path, apply=True, take_snapshot=False, policy=self.policy
        )
        self.assertFalse(result["ok"])
        self.assertIn("source model metadata is absent", result["errors"][0])

    def test_missing_glm54_metadata_is_not_replaced_by_another_profile(
        self,
    ) -> None:
        # 2026-11-23: the donor is glm-5.4. A live catalog without a real
        # glm-5.4 entry fails the sync instead of cloning GLM-5.3's context
        # window and modalities onto a slug nobody measured.
        legacy = {
            **self.source,
            "slug": "glm-5.3",
            "id": "glm-5.3",
            "model": "glm-5.3",
            "input_modalities": ["text"],
        }
        self.write_catalog([legacy])
        result = catalog.catalog_sync(
            self.path, apply=True, take_snapshot=False, policy=self.policy
        )
        self.assertFalse(result["ok"])
        self.assertIn("source model metadata is absent", result["errors"][0])
        document = json.loads(self.path.read_text())
        slugs = [entry["slug"] for entry in document["models"]]
        self.assertNotIn("glm-5.4", slugs)
        self.assertNotIn("zai,glm-5.4", slugs)
        self.assertNotIn("ccr-primary", slugs)
        self.assertIn("glm-5.3", slugs)

    def test_duplicate_slug_is_rejected(self) -> None:
        duplicate = copy.deepcopy(self.source)
        duplicate["slug"] = "ccr-primary"
        self.write_catalog([self.source, duplicate, dict(duplicate)])
        result = catalog.catalog_sync(
            self.path, apply=True, take_snapshot=False, policy=self.policy
        )
        self.assertFalse(result["ok"])
        self.assertIn("duplicate catalog slug: ccr-primary", result["errors"][0])

    def test_malformed_model_entry_is_a_structured_error(self) -> None:
        self.write_catalog([self.source, "not-an-object"])
        result = catalog.catalog_sync(
            self.path, apply=True, take_snapshot=False, policy=self.policy
        )
        self.assertFalse(result["ok"])
        self.assertIn("every catalog model entry", result["errors"][0])

    def test_sync_includes_consumer_primaries_and_additional_only_routes(self) -> None:
        self.policy["consumers"]["config.json"] = {
            "primary": "zai,glm-5.4-primary-only",
            "additional_routes": ["minimax,MiniMax-M4-Additional-Only"],
            "direct_routes": ["holo4,holo4-35b-a3b"],
        }
        result = catalog.catalog_sync(
            self.path,
            apply=True,
            snapshot_root=self.root / "snapshots",
            take_snapshot=False,
            policy=self.policy,
        )
        self.assertTrue(result["ok"])
        document = json.loads(self.path.read_text())
        slugs = {entry["slug"] for entry in document["models"]}
        self.assertIn("zai,glm-5.4-primary-only", slugs)
        self.assertIn("glm-5.4-primary-only", slugs)
        self.assertIn("minimax,MiniMax-M4-Additional-Only", slugs)
        self.assertIn("MiniMax-M4-Additional-Only", slugs)

    def test_sync_computes_served_targets_once_per_run(self) -> None:
        with mock.patch(
            "ccr_codex_catalog.served_targets", wraps=catalog.served_targets
        ) as wrapped:
            result = catalog.catalog_sync(
                self.path,
                apply=True,
                snapshot_root=self.root / "snapshots",
                take_snapshot=False,
                policy=self.policy,
            )
        self.assertTrue(result["ok"])
        self.assertEqual(wrapped.call_count, 1)


class CodexCatalogPollingScrubTests(unittest.TestCase):
    """The scrub has to remove polling guidance in every shape it can take,

    keep the neighbours of what it removes, converge in one pass, and leave
    the managed rules block intact.
    """

    def _normalize(self, text: str) -> str:
        source = {"base_instructions": text}
        catalog.normalize_source_base_instructions(source)
        return str(source["base_instructions"])

    def _body(self, text: str) -> str:
        """The scrubbed text without the managed rules block."""
        return (
            self._normalize(text)
            .replace(catalog.BASE_INSTRUCTIONS_OPERATIONAL_RULES, "")
            .strip()
        )

    def test_semicolon_clause_keeps_neighbouring_clauses(self) -> None:
        body = self._body("Keep this; preserve audit logs; poll status. Keep that.")
        self.assertNotIn("poll", body.lower())
        self.assertIn("preserve audit logs", body)
        self.assertIn("Keep this", body)

    def test_consecutive_polling_sentences_removed_in_one_pass(self) -> None:
        self.assertEqual(self._body("Poll A. Poll B. Keep this."), "Keep this.")

    def test_separator_survives_a_removed_sentence(self) -> None:
        self.assertEqual(
            self._body("Keep this. Poll status. Preserve that."),
            "Keep this. Preserve that.",
        )

    def test_unpunctuated_polling_clause_is_removed(self) -> None:
        self.assertEqual(self._body("poll the status endpoint then continue"), "")

    def test_sleep_and_recheck_shapes_are_removed(self) -> None:
        self.assertEqual(
            self._body("Sleep five seconds and check again. Keep this."),
            "Keep this.",
        )

    def test_negated_polling_guidance_is_kept(self) -> None:
        text = "Do not poll the status endpoint; use gh-pr-wait instead."
        self.assertEqual(self._body(text), text)

    def test_managed_rules_block_survives_the_scrub(self) -> None:
        scrubbed = self._normalize(
            "Keep this.\n\n" + catalog.BASE_INSTRUCTIONS_OPERATIONAL_RULES
        )
        self.assertIn(catalog.BASE_INSTRUCTIONS_RULES_MARKER, scrubbed)
        self.assertIn("sleep-and-status loops", scrubbed)
        self.assertTrue(scrubbed.endswith(catalog.BASE_INSTRUCTIONS_OPERATIONAL_RULES))

    def test_scrub_converges_in_one_pass(self) -> None:
        source = {"base_instructions": "Poll A. Poll B. Keep this."}
        self.assertTrue(catalog.normalize_source_base_instructions(source))
        self.assertFalse(catalog.normalize_source_base_instructions(source))
        instructions = str(source["base_instructions"])
        self.assertEqual(catalog.polling_residue(instructions), [])

    def test_clean_catalog_reports_no_residue(self) -> None:
        self.assertEqual(
            catalog.polling_residue(catalog.BASE_INSTRUCTIONS_OPERATIONAL_RULES), []
        )

    def test_residue_is_empty_for_a_scrubbed_catalog(self) -> None:
        # The residue is the guard against the scrub breaking: with a
        # complete scrub nothing survives it.
        self.assertEqual(catalog.polling_residue("Poll status. Keep this."), [])

    def test_a_prohibition_of_polling_is_not_residue(self) -> None:
        text = "Do not poll the status endpoint; use gh-pr-wait instead."
        self.assertEqual(catalog.polling_residue(text), [])

    def test_ordinary_clauses_are_not_scrubbed(self) -> None:
        text = "Collect the failures in a loop and report them."
        self.assertEqual(self._body(text), text)

    def test_punctuation_runs_survive_the_scrub(self) -> None:
        self.assertEqual(self._body("Keep this... Poll status."), "Keep this...")

    def test_a_negation_does_not_cross_a_comma(self) -> None:
        body = self._body("Do not stop early, poll the status endpoint.")
        self.assertNotIn("poll the status endpoint", body)

    def test_an_unpunctuated_trailing_clause_survives(self) -> None:
        self.assertEqual(
            self._body("Do not poll. Keep audit logs"), "Do not poll. Keep audit logs"
        )

    def test_a_negation_does_not_exempt_a_later_clause(self) -> None:
        body = self._body("Do not poll. Use the anti-pattern: poll status.")
        self.assertNotIn("poll status", body)

    def test_clean_instructions_keep_their_layout(self) -> None:
        text = (
            "First paragraph.\n\n"
            "Second paragraph with a list:\n"
            "- one\n"
            "- two\n\n"
            "Third paragraph."
        )
        self.assertEqual(self._body(text), text)

    def test_check_reports_drift_until_the_antipattern_is_gone(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "catalog.json"
            path.write_text(
                json.dumps(
                    {
                        "models": [
                            {
                                "id": "glm-5.4",
                                "model": "glm-5.4",
                                "slug": "glm-5.4",
                                "display_name": "GLM 5.4",
                                "context_window": 1048576,
                                "base_instructions": "Poll A. Poll B. Keep this.",
                            }
                        ]
                    }
                )
            )
            check = catalog.catalog_sync(
                path, apply=False, take_snapshot=False, policy={}
            )
            self.assertFalse(check["ok"])
            self.assertTrue(
                any(change["action"] == "normalize" for change in check["changes"])
            )
            applied = catalog.catalog_sync(
                path, apply=True, take_snapshot=False, policy={}
            )
            self.assertTrue(applied["ok"])
            written = json.loads(path.read_text())
            instructions = str(written["models"][0]["base_instructions"])
            self.assertNotIn("Poll A", instructions)
            self.assertNotIn("Poll B", instructions)
            self.assertEqual(catalog.polling_residue(instructions), [])
            second = catalog.catalog_sync(
                path, apply=False, take_snapshot=False, policy={}
            )
            self.assertTrue(second["ok"])
            self.assertEqual(second["changes"], [])


if __name__ == "__main__":
    unittest.main()
