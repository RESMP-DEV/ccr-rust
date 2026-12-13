#!/usr/bin/env python3
"""Tests for worker launch attribution across all supported launchers."""

from __future__ import annotations

import json
import sys
import unittest
from datetime import datetime
from pathlib import Path
from tempfile import TemporaryDirectory

SCRIPTS_DIR = Path(__file__).resolve().parents[1]
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import ccr_worker_usage as usage  # noqa: E402


class LauncherAttributionTests(unittest.TestCase):
    @staticmethod
    def _write_rollout(root: Path, relative: str, records: list[object]) -> Path:
        path = root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(
            "\n".join(json.dumps(record) for record in records) + "\n",
            encoding="utf-8",
        )
        return path

    def test_parent_session_counts_all_launchers_at_command_position(self) -> None:
        now = (
            datetime.now()
            .astimezone()
            .replace(hour=12, minute=0, second=0, microsecond=0)
        )
        stamp = now.isoformat()
        day_path = now.strftime("%Y/%m/%d")

        def meta(cwd: str) -> dict[str, object]:
            return {
                "timestamp": stamp,
                "type": "session_meta",
                "payload": {
                    "timestamp": stamp,
                    "cwd": cwd,
                    "originator": "codex-tui",
                },
            }

        def shell_call(command: str, call_id: str) -> dict[str, object]:
            return {
                "timestamp": stamp,
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": "exec_command",
                    "arguments": json.dumps({"cmd": command}),
                    "call_id": call_id,
                },
            }

        with TemporaryDirectory() as directory:
            root = Path(directory)
            self._write_rollout(
                root,
                f"{day_path}/rollout-launchers.jsonl",
                [
                    meta("/repo/launchers"),
                    {
                        "timestamp": stamp,
                        "type": "event_msg",
                        "payload": {
                            "type": "task_started",
                            "turn_attribution": {"turn_trigger": "user"},
                        },
                    },
                    {
                        "timestamp": stamp,
                        "type": "turn_context",
                        "payload": {"cwd": "/repo/launchers"},
                    },
                    shell_call("codex-ccr-worker --cwd /repo 'a'", "call-1"),
                    shell_call("ccr-worker --cwd /repo 'b'", "call-2"),
                    shell_call(
                        "ccr-worker-lease --cwd /repo -- pi-worker 'c'", "call-3"
                    ),
                    shell_call("cd /repo && pi-worker --model neon 'd'", "call-4"),
                    shell_call("echo start; summon --mode oneshot 'e'", "call-5"),
                    shell_call(
                        "echo x | agy --model claude-opus-5-5-high 'f'", "call-6"
                    ),
                    shell_call("(agy --model gemini-4-neon-high 'g')", "call-7"),
                    shell_call("FOO=bar ccr-worker --cwd /repo 'h'", "call-8"),
                    # Quoted / non-command-position occurrences must NOT count
                    shell_call("echo 'ccr-worker pi-worker summon agy'", "call-9"),
                    shell_call('rg "codex-ccr-worker" scripts/', "call-10"),
                    shell_call("echo ccr-worker-lease", "call-11"),
                ],
            )

            result = usage.summarize_parent_sessions(root, days=1)

        self.assertEqual(result.sessions, 1)
        self.assertEqual(result.root_parent_sessions, 1)
        self.assertEqual(result.sessions_with_no_worker_launch, 0)
        self.assertEqual(result.worker_launches, 8)
        self.assertEqual(result.items[0].worker_launches, 8)
        self.assertEqual(result.codex_ccr_worker_launches, 1)
        self.assertEqual(
            result.launcher_launches,
            {
                "agy": 2,
                "ccr-worker": 2,
                "ccr-worker-lease": 1,
                "codex-ccr-worker": 1,
                "pi-worker": 1,
                "summon": 1,
            },
        )

    def test_parent_session_ignores_quoted_launchers(self) -> None:
        now = (
            datetime.now()
            .astimezone()
            .replace(hour=12, minute=0, second=0, microsecond=0)
        )
        stamp = now.isoformat()
        day_path = now.strftime("%Y/%m/%d")

        with TemporaryDirectory() as directory:
            root = Path(directory)
            self._write_rollout(
                root,
                f"{day_path}/rollout-quoted.jsonl",
                [
                    {
                        "timestamp": stamp,
                        "type": "session_meta",
                        "payload": {
                            "timestamp": stamp,
                            "cwd": "/repo/quoted",
                            "originator": "codex-tui",
                        },
                    },
                    {
                        "timestamp": stamp,
                        "type": "event_msg",
                        "payload": {
                            "type": "task_started",
                            "turn_attribution": {"turn_trigger": "user"},
                        },
                    },
                    {
                        "timestamp": stamp,
                        "type": "response_item",
                        "payload": {
                            "type": "function_call",
                            "name": "exec_command",
                            "arguments": json.dumps(
                                {"cmd": 'printf "%s\\n" "ccr-worker" \'summon\' "agy"'}
                            ),
                            "call_id": "call-q",
                        },
                    },
                ],
            )

            result = usage.summarize_parent_sessions(root, days=1)

        self.assertEqual(result.sessions_with_no_worker_launch, 1)
        self.assertEqual(result.worker_launches, 0)
        self.assertEqual(result.codex_ccr_worker_launches, 0)


if __name__ == "__main__":
    unittest.main()
