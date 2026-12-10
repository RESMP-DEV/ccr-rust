#!/usr/bin/env python3
"""Unit tests for Codex compatibility probes in ccr_provider_smoke.py."""

from __future__ import annotations

import json
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ccr_provider_smoke as smoke


class CodexCompatSmokeTests(unittest.TestCase):
    def test_parallel_tools_stream_passes_with_two_valid_calls(self) -> None:
        sse_body = (
            "event: response.output_item.done\n"
            + "data: "
            + json.dumps(
                {
                    "type": "response.output_item.done",
                    "item": {
                        "type": "function_call",
                        "call_id": "call_1",
                        "name": "exec_command",
                        "arguments": '{"cmd":"pwd"}',
                    },
                }
            )
            + "\n\n"
            + "event: response.output_item.done\n"
            + "data: "
            + json.dumps(
                {
                    "type": "response.output_item.done",
                    "item": {
                        "type": "function_call",
                        "call_id": "call_2",
                        "name": "exec_command",
                        "arguments": '{"cmd":"ls"}',
                    },
                }
            )
            + "\n\n"
            + "event: response.completed\n"
            + 'data: {"type":"response.completed","response":{"status":"completed"}}\n\n'
        )
        with mock.patch.object(smoke, "run_curl", return_value=(200, sse_body, "")):
            res = smoke.run_responses_parallel_tools_stream(
                "http://127.0.0.1:3456",
                "gemini-api,gemini-4-hydrogen",
                "test",
                30,
                256,
            )
        self.assertTrue(res.ok, res.detail)
        self.assertEqual(res.detail, "ok (2 call(s))")

    def test_parallel_tools_stream_fails_on_concatenated_arguments(self) -> None:
        sse_body = (
            "event: response.output_item.done\n"
            + "data: "
            + json.dumps(
                {
                    "type": "response.output_item.done",
                    "item": {
                        "type": "function_call",
                        "call_id": "call_1",
                        "name": "exec_command",
                        "arguments": '{"cmd":"pwd"}{"cmd":"ls"}',
                    },
                }
            )
            + "\n\n"
            + "event: response.completed\n"
            + 'data: {"type":"response.completed","response":{"status":"completed"}}\n\n'
        )
        with mock.patch.object(smoke, "run_curl", return_value=(200, sse_body, "")):
            res = smoke.run_responses_parallel_tools_stream(
                "http://127.0.0.1:3456",
                "gemini-api,gemini-4-hydrogen",
                "test",
                30,
                256,
            )
        self.assertFalse(res.ok)
        self.assertIn("expected >=2 parallel function_call items", res.detail)

    def test_trailing_assistant_passes_and_rejects_400(self) -> None:
        ok_body = json.dumps({"object": "response", "status": "completed"})
        with mock.patch.object(smoke, "run_curl", return_value=(200, ok_body, "")):
            res = smoke.run_responses_trailing_assistant(
                "http://127.0.0.1:3456",
                "gemini-api,gemini-4-hydrogen",
                "test",
                30,
                64,
            )
        self.assertTrue(res.ok, res.detail)

        with mock.patch.object(
            smoke,
            "run_curl",
            return_value=(
                400,
                "Requests ending with a model turn are not supported.",
                "",
            ),
        ):
            bad = smoke.run_responses_trailing_assistant(
                "http://127.0.0.1:3456",
                "gemini-api,gemini-4-hydrogen",
                "test",
                30,
                64,
            )
        self.assertFalse(bad.ok)
        self.assertIn("HTTP 400", bad.detail)


if __name__ == "__main__":
    unittest.main()
