#!/usr/bin/env python3
"""Unit tests for ccr_json_contract_audit."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from io import StringIO
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import ccr_json_contract_audit as audit


class ScanTests(unittest.TestCase):
    def _scan(self, files: dict[str, str], include_tests: bool = False) -> dict:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for rel, text in files.items():
                target = root / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text(text)
            return audit.scan_tree(root, include_tests=include_tests)

    def test_prompt_only_unvalidated(self):
        report = self._scan(
            {
                "client.py": 'client = OpenAI()\nprompt = "Return only JSON"\nx = json.loads(reply)\n'
            }
        )
        self.assertEqual(report["classification"]["contract"], audit.KIND_PROMPT_ONLY)
        self.assertEqual(
            report["classification"]["anti_pattern"], "prompt_only_unvalidated"
        )
        self.assertEqual(report["summary"]["prompt_contracts"], 1)
        self.assertEqual(report["summary"]["parsers"], 1)

    def test_prompt_only_validated(self):
        report = self._scan(
            {
                "client.py": (
                    'client = OpenAI()\nprompt = "Return only JSON"\nx = json.loads(reply)\n'
                    "for attempt in range(3):\n    validate(x)\n"
                )
            }
        )
        self.assertEqual(report["classification"]["validation"], "present")
        self.assertEqual(report["classification"]["anti_pattern"], "none")

    def test_json_schema_request(self):
        report = self._scan(
            {
                "client.py": (
                    'r = c.post(url, json={"response_format": '
                    '{"type": "json_schema", "json_schema": {"strict": True}}})\n'
                )
            }
        )
        self.assertEqual(report["classification"]["contract"], audit.KIND_SCHEMA)
        self.assertEqual(report["summary"]["json_schema_requests"], 1)

    def test_json_object_request(self):
        report = self._scan(
            {
                "client.py": 'r = c.post(url, json={"response_format": {"type": "json_object"}})\n'
            }
        )
        self.assertEqual(report["classification"]["contract"], audit.KIND_JSON_OBJECT)

    def test_mixed_contract(self):
        report = self._scan(
            {
                "a.py": '{"response_format": {"type": "json_schema"}}\n',
                "b.py": 'prompt = "return JSON"\nx = json.loads(r)\n',
            }
        )
        self.assertEqual(report["classification"]["contract"], audit.KIND_MIXED)

    def test_tool_contract(self):
        report = self._scan(
            {
                "client.py": (
                    'r = c.chat.completions.create(tools=[{"type": "function"}], '
                    'tool_choice="auto")\n'
                )
            }
        )
        self.assertEqual(report["classification"]["contract"], audit.KIND_TOOL)

    def test_no_llm_calls(self):
        report = self._scan({"app.py": "print('hello')\n"})
        self.assertEqual(report["classification"]["contract"], audit.KIND_NONE)

    def test_tests_skipped_by_default(self):
        report = self._scan(
            {"tests/test_client.py": 'prompt = "return JSON"\nx = json.loads(r)\n'}
        )
        self.assertEqual(report["classification"]["contract"], audit.KIND_NONE)
        included = self._scan(
            {"tests/test_client.py": 'prompt = "return JSON"\nx = json.loads(r)\n'},
            include_tests=True,
        )
        self.assertEqual(included["classification"]["contract"], audit.KIND_PROMPT_ONLY)

    def test_conversation_validated_counts_as_call_site(self):
        report = self._scan(
            {
                "client.py": (
                    'prompt = "Return only JSON"\nx = json.loads(r)\n'
                    "conversation_validated(h, s, slices, validate)\n"
                )
            }
        )
        self.assertEqual(report["summary"]["call_sites"], 1)
        self.assertEqual(report["summary"]["validators"], 1)
        self.assertEqual(report["summary"]["unvalidated_prompt_files"], 0)

    def test_test_filename_skipped_outside_test_directory(self):
        files = {"test_client.py": 'prompt = "return JSON"\nx = json.loads(r)\n'}
        report = self._scan(files)
        self.assertEqual(report["classification"]["contract"], audit.KIND_NONE)
        included = self._scan(files, include_tests=True)
        self.assertEqual(included["classification"]["contract"], audit.KIND_PROMPT_ONLY)

    def test_missing_root_raises(self):
        with self.assertRaises(NotADirectoryError):
            audit.scan_tree(Path("/nonexistent/path/for/audit/test"))

    def test_evidence_lines(self):
        report = self._scan(
            {"client.py": 'prompt = "Return only JSON"\nx = json.loads(reply)\n'}
        )
        first = report["markers"]["prompt_contracts"][0]
        self.assertEqual(first["path"], "client.py")
        self.assertEqual(first["line"], 1)

    def test_cli_output_format_is_not_prompt_evidence(self):
        report = self._scan({"client.py": 'args = ["--output-format", "json"]\n'})
        self.assertEqual(report["summary"]["prompt_contracts"], 0)

    def test_json_field_access_is_not_prompt_evidence(self):
        report = self._scan({"client.py": "let reply = completion.json.to_string();\n"})
        self.assertEqual(report["summary"]["prompt_contracts"], 0)

    def test_prompt_match_does_not_cross_lines_in_code(self):
        found = audit.scan_text("x = Return two.\njson = 1\n")
        self.assertNotIn("prompt_contracts", found)

    def test_prompt_mentioning_parser_counts(self):
        found = audit.scan_text(
            'prompt = "Return only JSON; the parser reads the reply"\n'
        )
        self.assertIn("prompt_contracts", found)

    def test_multiline_template_literal_prompt_counts(self):
        text = "const prompt = `Return valid\nJSON.`;\n"
        found = audit.scan_text(text)
        self.assertIn("prompt_contracts", found)

    def test_quoted_header_value_with_instruction_is_not_prompt_evidence(self):
        report = self._scan(
            {"client.py": 'r = fetch(url, headers={"Content-Type": "Return JSON"})\n'}
        )
        self.assertEqual(report["summary"]["prompt_contracts"], 0)

    def test_instruction_inside_rejected_match_counts(self):
        text = 'reply = "content-type" + "return valid json"\n'
        found = audit.scan_text(text)
        self.assertIn("prompt_contracts", found)

    def test_prompt_after_header_on_same_line_counts(self):
        report = self._scan(
            {
                "client.py": (
                    'headers={"Content-Type": "application/json"}; '
                    'prompt = "Return JSON"\n'
                )
            }
        )
        self.assertEqual(report["summary"]["prompt_contracts"], 1)

    def test_backslash_continued_prompt_counts(self):
        text = 'prompt = "Respond with valid \\\n JSON."\n'
        found = audit.scan_text(text)
        self.assertIn("prompt_contracts", found)

    def test_header_plus_json_loads_is_not_prompt_evidence(self):
        report = self._scan(
            {
                "client.py": (
                    'r = fetch(url, headers={"Content-Type": "application/json"}); '
                    "reply = json.loads(r)\n"
                )
            }
        )
        self.assertEqual(report["summary"]["prompt_contracts"], 0)

    def test_prompt_concatenation_mentioning_content_type_counts(self):
        report = self._scan(
            {
                "client.py": 'prompt = "Content-Type: application/json. Return " + "only JSON"\n'
            }
        )
        self.assertEqual(report["summary"]["prompt_contracts"], 1)

    def test_panic_message_with_json_is_not_prompt_evidence(self):
        report = self._scan({"client.rs": 'panic!("reply must be json: {e}");\n'})
        self.assertEqual(report["summary"]["prompt_contracts"], 0)

    def test_error_macro_call_is_not_prompt_evidence(self):
        report = self._scan({"client.rs": 'tracing::error!("Return JSON");\n'})
        self.assertEqual(report["summary"]["prompt_contracts"], 0)

    def test_multiline_error_call_is_not_prompt_evidence(self):
        text = 'handle_error(\n    "Return JSON"\n);\n'
        found = audit.scan_text(text)
        self.assertNotIn("prompt_contracts", found)

    def test_error_handler_call_is_not_prompt_evidence(self):
        report = self._scan({"client.py": 'handle_error("Return JSON")\n'})
        self.assertEqual(report["summary"]["prompt_contracts"], 0)

    def test_bail_message_with_json_is_not_prompt_evidence(self):
        report = self._scan({"client.rs": 'bail!("reply must be JSON");\n'})
        self.assertEqual(report["summary"]["prompt_contracts"], 0)

    def test_error_string_with_json_is_not_prompt_evidence(self):
        report = self._scan(
            {"client.rs": 'const ERROR: &str = "error: expected return json";\n'}
        )
        self.assertEqual(report["summary"]["prompt_contracts"], 0)

    def test_previous_string_fragment_mentioning_error_does_not_reject(self):
        text = 'prompt = (\n    "Retry on error: "\n    "Return JSON only"\n)\n'
        found = audit.scan_text(text)
        self.assertIn("prompt_contracts", found)

    def test_prompt_next_to_expect_call_counts(self):
        text = (
            "let prompt = serde_json::to_string(&serde_json::json! "
            '({"content": "Return JSON"})).expect("serialize");\n'
        )
        found = audit.scan_text(text)
        self.assertIn("prompt_contracts", found)

    def test_prompt_next_to_unwrap_counts(self):
        text = 'prompt = "Return only JSON"; value = parsed.unwrap()\n'
        found = audit.scan_text(text)
        self.assertIn("prompt_contracts", found)

    def test_prefixed_error_string_is_not_prompt_evidence(self):
        report = self._scan({"client.py": 'error = f"reply must be JSON"\n'})
        self.assertEqual(report["summary"]["prompt_contracts"], 0)

    def test_continued_prefixed_error_string_is_not_prompt_evidence(self):
        text = 'error = (\n    f"reply must be JSON"\n)\n'
        found = audit.scan_text(text)
        self.assertNotIn("prompt_contracts", found)

    def test_inner_error_string_is_not_prompt_evidence(self):
        text = 'return Err(\n    "Return JSON"\n);\n'
        found = audit.scan_text(text)
        self.assertNotIn("prompt_contracts", found)

    def test_template_interpolation_is_not_prompt_evidence(self):
        report = self._scan({"client.js": "const prompt = `value: ${reply.json}`;\n"})
        self.assertEqual(report["summary"]["prompt_contracts"], 0)

    def test_comment_mentioning_error_does_not_reject_prompt(self):
        report = self._scan(
            {"client.py": 'prompt = "Return JSON only" # on error, retry\n'}
        )
        self.assertEqual(report["summary"]["prompt_contracts"], 1)

    def test_error_binding_on_previous_line_with_continuation_rejects(self):
        text = 'error = (\n    "Return JSON only"\n)\n'
        found = audit.scan_text(text)
        self.assertNotIn("prompt_contracts", found)

    def test_error_binding_on_previous_line_does_not_reject_prompt(self):
        text = 'except Exception as error:\n    prompt = "Return JSON only"\n'
        found = audit.scan_text(text)
        self.assertIn("prompt_contracts", found)

    def test_prompt_starting_with_error_counts(self):
        report = self._scan({"client.py": 'prompt = "error: Return JSON only"\n'})
        self.assertEqual(report["summary"]["prompt_contracts"], 1)

    def test_multiline_prompt_mentioning_unwrap_counts(self):
        text = 'prompt = """\nReply with JSON after unwrap\n"""\n'
        found = audit.scan_text(text)
        self.assertIn("prompt_contracts", found)

    def test_prompt_mentioning_error_counts(self):
        report = self._scan({"client.py": 'prompt = "Return JSON even on error"\n'})
        self.assertEqual(report["summary"]["prompt_contracts"], 1)

    def test_prompt_mentioning_unwrap_counts(self):
        report = self._scan({"client.py": 'prompt = "Reply with JSON after unwrap"\n'})
        self.assertEqual(report["summary"]["prompt_contracts"], 1)

    def test_err_constructor_with_json_is_not_prompt_evidence(self):
        report = self._scan(
            {"client.rs": 'return Err(anyhow!("reply must be json"));\n'}
        )
        self.assertEqual(report["summary"]["prompt_contracts"], 0)

    def test_content_type_header_code_is_not_prompt_evidence(self):
        report = self._scan(
            {
                "client.py": 'return fetch(url, {headers: {"Content-Type": "application/json"}})\n'
            }
        )
        self.assertEqual(report["summary"]["prompt_contracts"], 0)

    def test_prompt_mentioning_content_type_counts(self):
        report = self._scan(
            {
                "client.py": 'prompt = "Return JSON with Content-Type: application/json"\n'
            }
        )
        self.assertEqual(report["summary"]["prompt_contracts"], 1)

    def test_prompt_inside_json_macro_counts(self):
        found = audit.scan_text('serde_json::json!({"prompt": "Return JSON"})\n')
        self.assertIn("prompt_contracts", found)

    def test_split_prompt_inside_triple_quote_counts(self):
        found = audit.scan_text(
            'prompt = """\nRespond to the question with valid\nJSON.\n"""\n'
        )
        self.assertIn("prompt_contracts", found)

    def test_long_triple_quoted_prompt_counts(self):
        text = (
            'prompt = """\n' + "x" * 400 + "\nReturn only JSON\n" + "y" * 400 + '\n"""'
        )
        found = audit.scan_text(text)
        self.assertIn("prompt_contracts", found)

    def test_comment_after_odd_triple_quote_is_excluded(self):
        text = 'x = """\n# Return only JSON\n'
        found = audit.scan_text(text)
        self.assertNotIn("prompt_contracts", found)


class ProbeTests(unittest.TestCase):
    def _mock_post(
        self, content: str, served_model: str = "glm-5.4", status: int = 200
    ):
        raw = json.dumps(
            {
                "model": served_model,
                "choices": [{"message": {"content": content}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5},
            }
        )
        return mock.patch.object(
            audit,
            "_http_post_json",
            return_value=(status, raw, {"content-type": "application/json"}),
        )

    def test_schema_enforced(self):
        fixed_schema = {
            "type": "object",
            "properties": {"k_ab12": {"type": "string"}, "n_ab12": {"type": "integer"}},
            "required": ["k_ab12", "n_ab12"],
            "additionalProperties": False,
        }
        with mock.patch.object(
            audit, "_probe_schema", return_value=("k_ab12", "n_ab12", fixed_schema)
        ):
            with self._mock_post(json.dumps({"k_ab12": "x", "n_ab12": 7})) as post:
                report = audit.probe_route("http://x/v1", ["zai,glm-5.4"])
        self.assertEqual(report["summary"]["json_schema_all_enforced"], True)
        probe = report["probes"][0]
        self.assertEqual(probe["outcome"], "enforced")
        self.assertFalse(probe["fallback"])
        body = post.call_args_list[0][0][1]
        self.assertEqual(body["response_format"]["type"], "json_schema")
        required = body["response_format"]["json_schema"]["schema"]["required"]
        self.assertNotIn("name", required)
        self.assertNotIn("count", required)
        self.assertIn("name", body["messages"][0]["content"])

    def test_prompt_followed(self):
        with self._mock_post(json.dumps({"name": "x", "count": 1})):
            report = audit.probe_route("http://x/v1", ["zai,glm-5.4"])
        self.assertEqual(report["probes"][0]["outcome"], "prompt_followed")
        self.assertEqual(report["summary"]["json_schema_all_enforced"], False)

    def test_fallback(self):
        with self._mock_post(json.dumps({"k_ab12": "x", "n_ab12": 7})):
            report = audit.probe_route("http://x/v1", ["minimax,MiniMax-M3.1-Flash"])
        self.assertEqual(report["summary"]["fallbacks"], ["minimax,MiniMax-M3.1-Flash"])

    def test_http_error(self):
        with mock.patch.object(
            audit, "_http_post_json", return_value=(404, '{"error": "no route"}', {})
        ):
            report = audit.probe_route("http://x/v1", ["zai,glm-5.4"])
        self.assertEqual(report["probes"][0]["outcome"], "error")

    def test_invalid_content_json(self):
        with self._mock_post("not json"):
            report = audit.probe_route("http://x/v1", ["zai,glm-5.4"])
        self.assertEqual(report["probes"][0]["outcome"], "invalid_json")

    def test_schema_violation_is_not_enforced(self):
        fixed_schema = {
            "type": "object",
            "properties": {"k_ab12": {"type": "string"}, "n_ab12": {"type": "integer"}},
            "required": ["k_ab12", "n_ab12"],
            "additionalProperties": False,
        }
        with mock.patch.object(
            audit, "_probe_schema", return_value=("k_ab12", "n_ab12", fixed_schema)
        ):
            # Correct keys, wrong type for n_ab12.
            with self._mock_post(json.dumps({"k_ab12": "x", "n_ab12": "7"})):
                report = audit.probe_route("http://x/v1", ["zai,glm-5.4"])
        self.assertEqual(report["probes"][0]["outcome"], "schema_violation")
        self.assertEqual(report["summary"]["json_schema_all_enforced"], False)
        self.assertEqual(report["summary"]["json_schema_violation"], 1)

    def test_json_object_valid_and_invalid(self):
        with self._mock_post('"hello"'):
            report = audit.probe_route("http://x/v1", ["zai,glm-5.4"])
        self.assertEqual(report["probes"][1]["outcome"], "json_object_valid")
        self.assertEqual(report["summary"]["json_object_valid"], 1)
        with self._mock_post(""):
            report = audit.probe_route("http://x/v1", ["zai,glm-5.4"])
        self.assertEqual(report["probes"][1]["outcome"], "json_object_invalid")

    def test_unknown_served_model_is_not_fallback(self):
        raw = json.dumps(
            {"choices": [{"message": {"content": '{"k_ab12": "x", "n_ab12": 7}'}}]}
        )
        with mock.patch.object(
            audit,
            "_http_post_json",
            return_value=(200, raw, {"content-type": "application/json"}),
        ):
            report = audit.probe_route("http://x/v1", ["zai,glm-5.4"])
        schema_probe = report["probes"][0]
        self.assertFalse(schema_probe["fallback"])
        self.assertFalse(schema_probe["served_model_known"])
        self.assertEqual(report["summary"]["unknown_served_models"], ["zai,glm-5.4"])
        self.assertEqual(report["summary"]["fallbacks"], [])

    def test_redirects_are_refused(self):
        self.assertIsNone(
            audit._NoRedirect().redirect_request(
                None, None, 302, "Found", {}, "http://x"
            )
        )

    def test_malformed_choices_are_invalid_response(self):
        parsed = audit._parse_response(
            json.dumps({"model": "glm-5.4", "choices": "nope"})
        )
        self.assertEqual(parsed["state"], "invalid_response")
        self.assertIn("choices is not a list", parsed["error"])
        parsed = audit._parse_response(
            json.dumps({"model": "glm-5.4", "choices": ["nope"]})
        )
        self.assertEqual(parsed["state"], "invalid_response")
        self.assertIn("choices[0] is not an object", parsed["error"])

    def test_bearer_token_refused_over_non_loopback_http(self):
        with self.assertRaises(ValueError):
            audit._http_post_json(
                "http://example.com/v1/chat/completions", {}, 1, api_key="secret"
            )


class AuditTests(unittest.TestCase):
    def _run(
        self,
        code: str,
        enforced: bool | None,
        fallbacks: list[str] | None = None,
        demonstrated: bool | None = None,
        inconclusive: bool = False,
        unknown_served_models: list[str] | None = None,
    ) -> dict:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "client.py").write_text(code)
            if demonstrated is None:
                demonstrated = enforced is False
            fake_route = {
                "summary": {
                    "json_schema_all_enforced": enforced,
                    "fallbacks": fallbacks or [],
                    "json_schema_prompt_followed": 1 if demonstrated else 0,
                    "json_schema_other": 0,
                    "json_schema_violation": 0,
                    "json_schema_error": 1 if inconclusive else 0,
                    "json_schema_invalid": 0,
                    "unknown_served_models": unknown_served_models or [],
                },
                "probes": [],
            }
            with mock.patch.object(audit, "probe_route", return_value=fake_route):
                return audit.audit(root, "http://x/v1", ["zai,glm-5.4"])

    def test_prompt_only_validated_on_enforced_route_is_informational(self):
        report = self._run(
            'client = OpenAI()\nprompt = "Return only JSON"\nx = json.loads(r)\nfor attempt in range(3):\n    validate(x)\n',
            enforced=True,
        )
        self.assertEqual(report["verdict"]["id"], "prompt-only-on-schema-capable-route")
        self.assertEqual(report["verdict"]["severity"], "info")
        self.assertEqual(report["summary"]["high"], 0)

    def test_prompt_only_unvalidated_on_enforced_route_is_high(self):
        report = self._run(
            'prompt = "Return only JSON"\nx = json.loads(r)\n', enforced=True
        )
        self.assertEqual(report["verdict"]["id"], "prompt-only-unvalidated")
        self.assertEqual(report["verdict"]["severity"], "high")
        self.assertEqual(report["summary"]["high"], 1)

    def test_prompt_only_unvalidated_without_enforcement_is_medium(self):
        report = self._run(
            'prompt = "Return only JSON"\nx = json.loads(r)\n', enforced=False
        )
        self.assertEqual(report["verdict"]["id"], "prompt-only-unvalidated")
        self.assertEqual(report["verdict"]["severity"], "medium")

    def test_unvalidated_client_next_to_validated_client_is_flagged(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "validated.py").write_text(
                'client = OpenAI()\nprompt = "Return only JSON"\nx = json.loads(r)\n'
                "for attempt in range(3):\n    validate(x)\n"
            )
            (root / "client.py").write_text(
                'prompt = "Return only JSON"\nx = json.loads(r)\n'
            )
            fake_route = {
                "summary": {
                    "json_schema_all_enforced": True,
                    "fallbacks": [],
                    "json_schema_prompt_followed": 0,
                    "json_schema_other": 0,
                    "json_schema_violation": 0,
                    "json_schema_error": 0,
                    "json_schema_invalid": 0,
                    "unknown_served_models": [],
                },
                "probes": [],
            }
            with mock.patch.object(audit, "probe_route", return_value=fake_route):
                report = audit.audit(root, "http://x/v1", ["zai,glm-5.4"])
        self.assertEqual(report["verdict"]["id"], "prompt-only-unvalidated")
        self.assertEqual(report["verdict"]["severity"], "high")
        self.assertEqual(report["scan"]["summary"]["unvalidated_prompt_files"], 1)

    def test_probe_error_is_inconclusive_not_schema_drop(self):
        report = self._run(
            'r = c.post(url, json={"response_format": {"type": "json_schema"}})\n',
            enforced=None,
            demonstrated=False,
            inconclusive=True,
        )
        self.assertEqual(report["verdict"]["id"], "probe-inconclusive")
        self.assertEqual(report["verdict"]["severity"], "medium")

    def test_prompt_only_unverified_route_is_medium(self):
        report = self._run(
            'client = OpenAI()\nprompt = "Return only JSON"\nx = json.loads(r)\n'
            "for attempt in range(3):\n    validate(x)\n",
            enforced=None,
            demonstrated=False,
            inconclusive=True,
        )
        self.assertEqual(report["verdict"]["id"], "prompt-only-unverified-route")
        self.assertEqual(report["verdict"]["severity"], "medium")

    def test_unknown_served_model_is_low(self):
        report = self._run(
            'r = c.post(url, json={"response_format": {"type": "json_schema"}})\n',
            enforced=True,
            unknown_served_models=["zai,glm-5.4"],
        )
        self.assertEqual(report["verdict"]["severity"], "low")
        self.assertEqual(report["verdict"]["id"], "served-model-unknown")

    def test_fail_on_high_blocks_an_inconclusive_probe(self):
        report = {
            "summary": {"high": 0, "medium": 1, "low": 0, "info": 0},
            "verdict": {"id": "probe-inconclusive", "severity": "medium"},
            "findings": [],
        }
        self.assertEqual(audit._audit_exit(report, "high"), 1)

    def test_schema_requested_but_route_drops(self):
        report = self._run(
            'r = c.post(url, json={"response_format": {"type": "json_schema"}})\n',
            enforced=False,
        )
        self.assertEqual(report["verdict"]["id"], "schema-requested-but-route-drops")
        self.assertEqual(report["verdict"]["severity"], "high")

    def test_fallback_is_medium(self):
        report = self._run(
            'r = c.post(url, json={"response_format": {"type": "json_schema"}})\n',
            enforced=True,
            fallbacks=["minimax,MiniMax-M3.1-Flash"],
        )
        self.assertEqual(report["verdict"]["severity"], "medium")

    def test_clean_repo(self):
        report = self._run("print('hello')\n", enforced=True)
        self.assertEqual(report["verdict"]["id"], "clean")
        self.assertEqual(report["summary"]["high"], 0)


class CliTests(unittest.TestCase):
    def _capture(self):
        buffer = StringIO()
        return mock.patch("sys.stdout", buffer), buffer

    def test_selftest(self):
        patcher, buffer = self._capture()
        with patcher:
            code = audit.main(["selftest"])
        self.assertEqual(code, 0)
        payload = json.loads(buffer.getvalue())
        self.assertTrue(payload["ok"])

    def test_scan_json_and_fail_on(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "client.py").write_text(
                'prompt = "return JSON"\nx = json.loads(r)\n'
            )
            patcher, buffer = self._capture()
            with patcher:
                code = audit.main(["scan", "--root", tmp, "--json"])
            self.assertEqual(code, 0)
            payload = json.loads(buffer.getvalue())
            self.assertEqual(
                payload["classification"]["contract"], audit.KIND_PROMPT_ONLY
            )
            patcher, buffer = self._capture()
            with patcher:
                code = audit.main(
                    ["scan", "--root", tmp, "--json", "--fail-on", "anti-pattern"]
                )
            self.assertEqual(code, 1)

    def test_probe_fail_on_not_enforced(self):
        raw = json.dumps(
            {
                "model": "glm-5.4",
                "choices": [{"message": {"content": '{"name": "x", "count": 1}'}}],
            }
        )
        with mock.patch.object(
            audit,
            "_http_post_json",
            return_value=(200, raw, {"content-type": "application/json"}),
        ):
            patcher, buffer = self._capture()
            with patcher:
                code = audit.main(
                    [
                        "probe",
                        "--base-url",
                        "http://x/v1",
                        "--model",
                        "zai,glm-5.4",
                        "--json",
                    ]
                )
            self.assertEqual(code, 0)
            payload = json.loads(buffer.getvalue())
            self.assertEqual(payload["summary"]["json_schema_all_enforced"], False)
        with mock.patch.object(
            audit,
            "_http_post_json",
            return_value=(200, raw, {"content-type": "application/json"}),
        ):
            patcher, _ = self._capture()
            with patcher:
                code = audit.main(
                    [
                        "probe",
                        "--base-url",
                        "http://x/v1",
                        "--model",
                        "zai,glm-5.4",
                        "--json",
                        "--fail-on",
                        "not-enforced",
                    ]
                )
            self.assertEqual(code, 1)


if __name__ == "__main__":
    unittest.main()
