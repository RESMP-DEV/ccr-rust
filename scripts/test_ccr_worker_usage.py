#!/usr/bin/env python3
"""Tests for CCR worker usage summaries."""

from __future__ import annotations

import io
import json
import unittest
from contextlib import redirect_stdout
from datetime import date, datetime, timedelta
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import ccr_worker_usage as usage


def fixed_timestamp() -> tuple[str, str]:
    """A reproducible noon timestamp and the rollout directory it belongs to."""
    now = (
        datetime.now().astimezone().replace(hour=12, minute=0, second=0, microsecond=0)
    )
    return now.isoformat(), now.strftime("%Y/%m/%d")


def session_meta(
    stamp: str, cwd: str, originator: str = "codex-tui"
) -> dict[str, object]:
    """A Codex session_meta rollout record."""
    return {
        "timestamp": stamp,
        "type": "session_meta",
        "payload": {
            "timestamp": stamp,
            "cwd": cwd,
            "originator": originator,
        },
    }


def shell_call(stamp: str, command: str, call_id: str) -> dict[str, object]:
    """An exec_command function_call rollout record."""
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


class WorkerUsageTests(unittest.TestCase):
    def test_launcher_attribution_recognizes_agy_ccr_worker(self) -> None:
        self.assertIn("agy-ccr-worker", usage.LAUNCHER_COMMANDS)
        counts = usage.count_launcher_launches(
            "agy-ccr-worker --cwd /repo 'brief' && agy --model gemini-4-neon-high 'x'"
        )
        self.assertEqual(counts, {"agy-ccr-worker": 1, "agy": 1})
        self.assertEqual(
            usage.count_launcher_launches("echo 'agy-ccr-worker'"),
            {},
        )

    def test_launcher_attribution_counts_omp_worker_and_loop_launches(self) -> None:
        self.assertIn("omp-worker", usage.LAUNCHER_COMMANDS)
        self.assertNotIn("pi-worker", usage.LAUNCHER_COMMANDS)
        self.assertEqual(
            usage.count_launcher_launches(
                "for i in 1 2; do omp-worker --parent-session s 'x'; done"
            ),
            {"omp-worker": 1},
        )
        self.assertEqual(
            usage.count_launcher_launches(
                "env CCR_PARENT_SESSION=s omp-worker --cwd /repo 'x'"
            ),
            {"omp-worker": 1},
        )
        self.assertEqual(
            usage.count_launcher_launches("nohup ccr-worker-lease --omp-neon 'x'"),
            {"ccr-worker-lease": 1},
        )
        self.assertEqual(
            usage.count_launcher_launches("env -i CCR_PARENT_SESSION=s omp-worker 'x'"),
            {"omp-worker": 1},
        )
        self.assertEqual(
            usage.count_launcher_launches("env -- omp-worker 'x'"),
            {"omp-worker": 1},
        )
        self.assertEqual(
            usage.count_launcher_launches("nohup -- ccr-worker-lease 'x'"),
            {"ccr-worker-lease": 1},
        )
        self.assertEqual(
            usage.count_launcher_launches("command -p ccr-worker 'x'"),
            {"ccr-worker": 1},
        )
        self.assertEqual(usage.count_launcher_launches("command -v ccr-worker"), {})

    def test_parse_listener_metrics_reads_active_and_tier_counters(self) -> None:
        metrics = """# HELP ccr_active_requests Current
ccr_active_requests 2
ccr_requests_total{tier="zai"} 28
ccr_requests_total{tier="minimax"} 1
ccr_requests_total{tier="other"} 1e+06
ccr_requests_total{tier="zai"} 4
"""
        result = usage.parse_listener_metrics(metrics, "http://127.0.0.1:3457/metrics")
        self.assertEqual(result.active_requests, 2)
        self.assertEqual(
            result.tier_requests, {"minimax": 1, "other": 1000000, "zai": 4}
        )

    def test_nonloopback_listener_is_rejected(self) -> None:
        for url in (
            "https://127.0.0.1/metrics",
            "http://example.com@127.0.0.1/metrics",
        ):
            with self.assertRaises(ValueError):
                usage.validate_local_http_url(url)

    def test_listener_hostname_must_resolve_only_to_loopback(self) -> None:
        with (
            patch.object(
                usage.socket,
                "getaddrinfo",
                return_value=[(None, None, None, None, ("10.0.0.1", 0))],
            ),
            self.assertRaisesRegex(ValueError, "loopback"),
        ):
            usage.validate_local_http_url("http://localhost/metrics")

    def test_metrics_opener_never_follows_redirects(self) -> None:
        handler = usage.NoRedirectHandler()
        self.assertIsNone(
            handler.redirect_request(
                req=None,
                fp=None,
                code=302,
                msg="Found",
                headers=None,
                newurl="http://example.test/metrics",
            )
        )

        with patch.object(
            usage.socket,
            "getaddrinfo",
            return_value=[(None, None, None, None, ("::1", 0))],
        ):
            usage.validate_local_http_url("http://localhost/metrics")

    def test_run_summary_counts_only_requested_local_dates(self) -> None:
        with TemporaryDirectory() as directory:
            root = Path(directory)
            records = [
                (
                    (date.today() - timedelta(days=2)).strftime("%Y%m%d")
                    + "-010101-old",
                    {"outcome": "completed"},
                ),
                (
                    date.today().strftime("%Y%m%d") + "-010101-one",
                    {
                        "outcome": "completed",
                        "timeout_profile": "review",
                        "requested_route": "zai,glm-5.3-flash",
                        "read_only": True,
                        "network_allowed": False,
                        "elapsed_seconds": 12.5,
                    },
                ),
                (
                    date.today().strftime("%Y%m%d") + "-020202-two",
                    {
                        "outcome": "timed_out",
                        "timeout_profile": "review",
                        "requested_route": "zai,glm-5.3-flash",
                        "read_only": True,
                        "network_allowed": True,
                        "elapsed_seconds": 2.5,
                    },
                ),
                (
                    date.today().strftime("%Y%m%d") + "-030303-bad",
                    ["not", "an", "object"],
                ),
                (
                    date.today().strftime("%Y%m%d") + "-040304-bad-elapsed",
                    {"outcome": "completed", "elapsed_seconds": "not-a-number"},
                ),
                (
                    "99999999-050305-invalid-date",
                    {"outcome": "completed"},
                ),
            ]
            for name, status in records:
                run_dir = root / name
                run_dir.mkdir()
                (run_dir / "status.json").write_text(
                    json.dumps(status), encoding="utf-8"
                )
            orphan = root / (date.today().strftime("%Y%m%d") + "-060306-orphan")
            orphan.mkdir()
            (orphan / "events.jsonl").write_text("", encoding="utf-8")

            result = usage.summarize_runs(root, days=1)

        self.assertEqual(result.runs, 5)
        self.assertEqual(
            result.outcomes,
            {
                "completed": 1,
                "receipt_pending": 1,
                "timed_out": 1,
                "unreadable": 2,
            },
        )
        self.assertEqual(result.timeout_profiles, {"review": 2})
        self.assertEqual(result.requested_routes, {"zai,glm-5.3-flash": 2})
        self.assertEqual((result.read_only, result.network_allowed), (2, 1))
        self.assertEqual(result.elapsed_seconds_total, 15.0)

    @staticmethod
    def write_rollout(root: Path, relative: str, records: list[object]) -> Path:
        path = root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(
            "\n".join(
                record if isinstance(record, str) else json.dumps(record)
                for record in records
            )
            + "\n",
            encoding="utf-8",
        )
        return path

    def test_parent_session_summary_counts_codex_tui_delegation(self) -> None:
        now = (
            datetime.now()
            .astimezone()
            .replace(hour=12, minute=0, second=0, microsecond=0)
        )
        stamp = now.isoformat()
        old_stamp = (now - timedelta(days=3)).isoformat()
        day_path = now.strftime("%Y/%m/%d")

        def meta(originator: str, cwd: str, when: str) -> dict[str, object]:
            return {
                "timestamp": when,
                "type": "session_meta",
                "payload": {
                    "timestamp": when,
                    "cwd": cwd,
                    "originator": originator,
                },
            }

        def response(payload: dict[str, object]) -> dict[str, object]:
            return {"timestamp": stamp, "type": "response_item", "payload": payload}

        def shell_call(command: str, call_id: str) -> dict[str, object]:
            return response(
                {
                    "type": "function_call",
                    "name": "exec_command",
                    "arguments": json.dumps({"cmd": command}),
                    "call_id": call_id,
                }
            )

        ledger = "Workers: audit\nParent-only: acceptance\nTerminal budget: two"
        with TemporaryDirectory() as directory:
            root = Path(directory)
            self.write_rollout(
                root,
                f"{day_path}/rollout-a.jsonl",
                [
                    meta("codex-tui", "/repo/a", stamp),
                    {
                        "timestamp": stamp,
                        "type": "event_msg",
                        "payload": {
                            "type": "task_started",
                            "turn_attribution": {"turn_trigger": "user"},
                        },
                    },
                    response(
                        {
                            "type": "message",
                            "role": "user",
                            "content": [
                                {
                                    "type": "input_text",
                                    "text": "PROMPT_TEXT_MUST_NOT_LEAK",
                                }
                            ],
                        }
                    ),
                    {
                        "timestamp": stamp,
                        "type": "turn_context",
                        "payload": {"cwd": "/repo/a"},
                    },
                    {
                        "timestamp": stamp,
                        "type": "turn_context",
                        "payload": {"cwd": "/repo/a"},
                    },
                    shell_call(
                        "codex-ccr-worker --cwd /repo/a --read-only 'brief'",
                        "call-1",
                    ),
                    response(
                        {
                            "type": "function_call",
                            "name": "create_thread",
                            "arguments": json.dumps({"prompt": "child task"}),
                            "call_id": "call-2",
                        }
                    ),
                    shell_call(
                        "codex-ccr-worker --cwd /repo/a 'brief'",
                        "call-3",
                    ),
                    response(
                        {
                            "type": "function_call",
                            "name": "shell",
                            "arguments": json.dumps(
                                {"command": ["bash", "-lc", "rg ledger docs"]}
                            ),
                            "call_id": "call-4",
                        }
                    ),
                    response(
                        {
                            "type": "function_call",
                            "name": "apply_patch",
                            "arguments": "*** Begin Patch",
                            "call_id": "call-5",
                        }
                    ),
                    response(
                        {
                            "type": "message",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": ledger}],
                        }
                    ),
                    {
                        "timestamp": stamp,
                        "type": "event_msg",
                        "payload": {"type": "agent_message", "message": ledger},
                    },
                    "{not-json",
                ],
            )
            self.write_rollout(
                root,
                f"{day_path}/rollout-b.jsonl",
                [
                    meta("codex-tui", "/repo/b", stamp),
                    {
                        "timestamp": stamp,
                        "type": "turn_context",
                        "payload": {"cwd": "/repo/b"},
                    },
                    shell_call("rg ledger docs", "call-6"),
                    response(
                        {
                            "type": "message",
                            "role": "assistant",
                            "content": [
                                {
                                    "type": "output_text",
                                    "text": "Workers: partial only",
                                }
                            ],
                        }
                    ),
                ],
            )
            self.write_rollout(
                root,
                f"{day_path}/rollout-c.jsonl",
                [
                    meta("codex_cli_rs", "/repo/c", stamp),
                    {
                        "timestamp": stamp,
                        "type": "turn_context",
                        "payload": {"cwd": "/repo/c"},
                    },
                ],
            )
            self.write_rollout(
                root,
                f"{day_path}/rollout-old.jsonl",
                [
                    meta("codex-tui", "/repo/old", old_stamp),
                    {
                        "timestamp": old_stamp,
                        "type": "turn_context",
                        "payload": {"cwd": "/repo/old"},
                    },
                ],
            )
            (root / day_path / "notes.txt").write_text("ignored", encoding="utf-8")

            result = usage.summarize_parent_sessions(root, days=1)

        self.assertEqual(result.sessions, 2)
        self.assertEqual(result.root_parent_sessions, 1)
        self.assertEqual(result.native_child_sessions, 1)
        self.assertEqual(result.sessions_with_native_child_delegation, 1)
        self.assertEqual(result.sessions_with_no_worker_launch, 0)
        self.assertEqual(result.turns, 3)
        self.assertEqual(result.tool_calls, 6)
        self.assertEqual(result.shell_calls, 4)
        self.assertEqual(result.native_child_tool_calls, 1)
        self.assertEqual(result.codex_ccr_worker_launches, 2)
        self.assertEqual(result.create_thread_launches, 1)
        self.assertEqual(result.ledger_messages, 1)
        self.assertEqual(result.malformed_lines, 1)
        self.assertEqual(
            [record.session for record in result.items],
            [f"{day_path}/rollout-a.jsonl", f"{day_path}/rollout-b.jsonl"],
        )
        first, second = result.items
        self.assertEqual(first.cwd, "/repo/a")
        self.assertEqual((first.turns, first.tool_calls, first.shell_calls), (2, 5, 3))
        self.assertEqual(first.codex_ccr_worker_launches, 2)
        self.assertEqual(first.create_thread_launches, 1)
        self.assertEqual(first.ledger_messages, 1)
        self.assertFalse(first.native_child)
        self.assertEqual(second.cwd, "/repo/b")
        self.assertEqual(second.codex_ccr_worker_launches, 0)
        self.assertTrue(second.native_child)

        json_output = io.StringIO()
        with redirect_stdout(json_output):
            usage.print_usage(None, None, json_output=True, parent_sessions=result)
        payload = json.loads(json_output.getvalue())["parent_sessions"]
        self.assertEqual(payload["sessions"], 2)
        self.assertEqual(payload["root_parent_sessions"], 1)
        self.assertEqual(payload["native_child_sessions"], 1)
        self.assertEqual(payload["sessions_with_native_child_delegation"], 1)
        self.assertEqual(payload["sessions_with_no_worker_launch"], 0)
        self.assertEqual(payload["native_child_tool_calls"], 1)
        self.assertEqual(
            [item["native_child"] for item in payload["items"]], [False, True]
        )
        self.assertNotIn("PROMPT_TEXT_MUST_NOT_LEAK", json_output.getvalue())

        text_output = io.StringIO()
        with redirect_stdout(text_output):
            usage.print_usage(None, None, json_output=False, parent_sessions=result)
        rendered = text_output.getvalue()
        self.assertIn("parent_sessions: last 1 day(s), sessions=2", rendered)
        self.assertIn("root_parent_sessions=1", rendered)
        self.assertIn("native_child_sessions=1", rendered)
        self.assertIn("sessions_with_native_child_delegation=1", rendered)
        self.assertIn("sessions_with_no_worker_launch=0", rendered)
        self.assertIn("native_child_tool_calls=1", rendered)
        self.assertIn("native_child=False", rendered)
        self.assertIn("native_child=True", rendered)
        self.assertNotIn("PROMPT_TEXT_MUST_NOT_LEAK", rendered)

    def test_parent_session_summary_classifies_first_turn_trigger(self) -> None:
        stamp, day_path = fixed_timestamp()

        def task_started(trigger: object) -> dict[str, object]:
            return {
                "timestamp": stamp,
                "type": "event_msg",
                "payload": {
                    "type": "task_started",
                    "turn_attribution": {"turn_trigger": trigger},
                },
            }

        with TemporaryDirectory() as directory:
            root = Path(directory)
            self.write_rollout(
                root,
                f"{day_path}/rollout-a-root.jsonl",
                [
                    session_meta(stamp, "/repo/root"),
                    task_started("user"),
                    task_started(None),
                    {
                        "timestamp": stamp,
                        "type": "turn_context",
                        "payload": {"cwd": "/repo/root"},
                    },
                    shell_call(stamp, "rg ledger docs", "call-root"),
                ],
            )
            self.write_rollout(
                root,
                f"{day_path}/rollout-b-child.jsonl",
                [
                    session_meta(stamp, "/repo/child"),
                    task_started(None),
                    task_started("user"),
                    {
                        "timestamp": stamp,
                        "type": "turn_context",
                        "payload": {"cwd": "/repo/child"},
                    },
                    shell_call(stamp, "rg child docs", "call-child-1"),
                    shell_call(stamp, "rg child tests", "call-child-2"),
                ],
            )

            result = usage.summarize_parent_sessions(root, days=1)

        self.assertEqual(result.sessions, 2)
        self.assertEqual(result.root_parent_sessions, 1)
        self.assertEqual(result.native_child_sessions, 1)
        self.assertEqual(result.sessions_with_no_worker_launch, 1)
        self.assertEqual(result.native_child_tool_calls, 2)
        self.assertEqual(result.tool_calls, 3)
        root_item, child_item = result.items
        self.assertFalse(root_item.native_child)
        self.assertTrue(child_item.native_child)
        self.assertEqual(root_item.codex_ccr_worker_launches, 0)
        self.assertEqual(child_item.codex_ccr_worker_launches, 0)

    def test_missing_sessions_root_is_rejected(self) -> None:
        with (
            TemporaryDirectory() as directory,
            self.assertRaisesRegex(ValueError, "--sessions-root must be an existing"),
        ):
            usage.summarize_parent_sessions(Path(directory) / "missing", days=1)

    def test_parent_sessions_argument_rules(self) -> None:
        args = usage.parse_args(
            [
                "--parent-sessions",
                "--sessions-root",
                "codex-sessions",
                "--days",
                "3",
            ]
        )
        self.assertTrue(args.parent_sessions)
        self.assertEqual(args.sessions_root, Path("codex-sessions"))
        self.assertEqual(args.days, 3)
        for argv in (
            ["--parent-sessions", "--runs-only"],
            ["--parent-sessions", "--listener-only"],
            ["--sessions-root", "codex-sessions"],
        ):
            with self.subTest(argv=argv), self.assertRaises(SystemExit):
                usage.parse_args(argv)

    def test_missing_runs_directory_is_not_reported_as_zero_runs(self) -> None:
        with (
            TemporaryDirectory() as directory,
            self.assertRaisesRegex(ValueError, "--runs-dir must be an existing"),
        ):
            usage.summarize_runs(Path(directory) / "missing", days=1)

    def test_mutually_exclusive_modes_are_rejected(self) -> None:
        with self.assertRaises(SystemExit):
            usage.parse_args(["--runs-only", "--listener-only"])


if __name__ == "__main__":
    unittest.main()
