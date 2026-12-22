#!/usr/bin/env python3
"""Tests for worker launch attribution across all supported launchers."""

from __future__ import annotations

import importlib.util
import json
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

SCRIPTS_DIR = Path(__file__).resolve().parents[1]
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import ccr_worker_usage as usage  # noqa: E402


def _load_parent_test_fixtures():
    path = SCRIPTS_DIR / "test_ccr_worker_usage.py"
    spec = importlib.util.spec_from_file_location(
        "_ccr_worker_usage_test_fixtures", path
    )
    if spec is None or spec.loader is None:
        raise ImportError(f"Unable to load {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


_TEST_FIXTURES = _load_parent_test_fixtures()
fixed_timestamp = _TEST_FIXTURES.fixed_timestamp
session_meta = _TEST_FIXTURES.session_meta
shell_call = _TEST_FIXTURES.shell_call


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
        stamp, day_path = fixed_timestamp()

        with TemporaryDirectory() as directory:
            root = Path(directory)
            self._write_rollout(
                root,
                f"{day_path}/rollout-launchers.jsonl",
                [
                    session_meta(stamp, "/repo/launchers"),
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
                    shell_call(stamp, "codex-ccr-worker --cwd /repo 'a'", "call-1"),
                    shell_call(stamp, "ccr-worker --cwd /repo 'b'", "call-2"),
                    shell_call(
                        stamp,
                        "ccr-worker-lease --cwd /repo -- omp-worker 'c'",
                        "call-3",
                    ),
                    shell_call(
                        stamp, "cd /repo && omp-worker --model neon 'd'", "call-4"
                    ),
                    shell_call(
                        stamp, "echo start; summon --mode oneshot 'e'", "call-5"
                    ),
                    shell_call(
                        stamp, "echo x | agy --model claude-opus-5-5-high 'f'", "call-6"
                    ),
                    shell_call(stamp, "(agy --model gemini-4-neon-high 'g')", "call-7"),
                    shell_call(stamp, "FOO=bar ccr-worker --cwd /repo 'h'", "call-8"),
                    # Quoted / non-command-position occurrences must NOT count
                    shell_call(
                        stamp, "echo 'ccr-worker omp-worker summon agy'", "call-9"
                    ),
                    shell_call(stamp, 'rg "codex-ccr-worker" scripts/', "call-10"),
                    shell_call(stamp, "echo ccr-worker-lease", "call-11"),
                    shell_call(stamp, "agy-ccr-worker --cwd /repo 'i'", "call-12"),
                ],
            )

            result = usage.summarize_parent_sessions(root, days=1)

        self.assertEqual(result.sessions, 1)
        self.assertEqual(result.root_parent_sessions, 1)
        self.assertEqual(result.sessions_with_no_worker_launch, 0)
        self.assertEqual(result.worker_launches, 9)
        self.assertEqual(result.items[0].worker_launches, 9)
        self.assertEqual(result.codex_ccr_worker_launches, 1)
        self.assertEqual(
            result.launcher_launches,
            {
                "agy": 2,
                "agy-ccr-worker": 1,
                "ccr-worker": 2,
                "ccr-worker-lease": 1,
                "codex-ccr-worker": 1,
                "omp-worker": 1,
                "summon": 1,
            },
        )

    def test_parent_session_ignores_quoted_launchers(self) -> None:
        stamp, day_path = fixed_timestamp()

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
