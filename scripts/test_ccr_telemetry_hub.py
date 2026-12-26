#!/usr/bin/env python3
"""Hermetic tests for the CCR telemetry hub collector."""

from __future__ import annotations

import json
import tempfile
import threading
import unittest
from contextlib import redirect_stdout
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import StringIO
from pathlib import Path
from typing import Any, cast
from unittest import mock

import ccr_telemetry_hub as hub

CONFIG_NAMES = ("config.json", "config-auth.json", "workers.json", "reviewers.json")
WATCH_NAMES = ("ccr-anomaly", "canary-fleet", "harness-canary")
FRESH_QUOTA = {
    "captured_at": 1_766_600_000_000,
    "end_time": 1_766_603_600_000,
    "interval_remaining_pct": 82.0,
    "weekly_end_time": 1_766_646_000_000,
    "weekly_remaining_pct": 55.0,
}


def _iso(value: datetime) -> str:
    return value.isoformat().replace("+00:00", "Z")


def _watch_wrapper(recorded_at: datetime, ok: bool = True) -> dict[str, Any]:
    return {
        "command": ["true"],
        "error": None,
        "exit_code": 0 if ok else 1,
        "ok": ok,
        "payload": {},
        "recorded_at": _iso(recorded_at),
        "stderr": "",
    }


def _capability_config() -> dict[str, Any]:
    return {
        "Providers": [
            {"name": "zai", "api_key": "${CCR_ZAI_API_KEY}", "maxInflight": 4}
        ],
        "Router": {
            "default": "zai,glm-5.3",
            "hedging": {"delayMs": 250},
            "stickySessions": True,
            "dynamicOrder": True,
            "policySha256": "a" * 64,
        },
    }


class _StubHandler(BaseHTTPRequestHandler):
    server_version = "TelemetryHubTestStub/1.0"

    def do_GET(self) -> None:
        path = self.path
        routes = cast(dict[str, Any], getattr(self.server, "routes"))
        body = routes.get(path)
        if body is None:
            payload = json.dumps({"error": f"no route for {path}"}).encode()
            self.send_response(404)
        else:
            payload = json.dumps(body).encode()
            self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, format: str, *args: Any) -> None:
        return


class _StubServer(ThreadingHTTPServer):
    def __init__(self, routes: dict[str, Any]) -> None:
        super().__init__(("127.0.0.1", 0), _StubHandler)
        self.routes = routes


class TelemetryHubTests(unittest.TestCase):
    def setUp(self) -> None:
        self.directory = tempfile.TemporaryDirectory(prefix="ccr-telemetry-hub-test-")
        self.addCleanup(self.directory.cleanup)
        self.base = Path(self.directory.name)
        self.ccr_root = self.base / "claude-code-router"
        self.state_root = self.base / "state"
        self.repo_root = self.base / "repo"
        self.ccr_root.mkdir()
        self.state_root.mkdir()
        self.repo_root.mkdir()
        self.now = datetime.now(tz=timezone.utc)
        self.policy_sha256 = "a" * 64
        self.health = {
            "ok": True,
            "policy_sha256": self.policy_sha256,
            "build_sha": None,
        }
        self.routes = {
            "/health?details=1": self.health,
            "/v1/usage": {},
            "/v1/throughput": [],
        }
        self.server = _StubServer(self.routes)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.addCleanup(self._stop_server)
        self.base_url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.listener_base_urls = {lane: self.base_url for lane, _, _ in hub.LISTENERS}

    def _stop_server(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)

    def _write_configs(self, capability_error: bool = False) -> None:
        for name in CONFIG_NAMES:
            config = _capability_config()
            if capability_error:
                del config["Router"]["hedging"]
                del config["Router"]["stickySessions"]
            (self.ccr_root / name).write_text(json.dumps(config))
            if capability_error:
                # Keep the policy comparison absent so the listener cannot add
                # a second unrelated error to the expected finding.
                config["Router"].pop("policySha256", None)
                (self.ccr_root / name).write_text(json.dumps(config))

    def _write_fresh_telemetry(self) -> None:
        telemetry = self.state_root / "telemetry-watch"
        telemetry.mkdir(parents=True)
        for name in WATCH_NAMES:
            (telemetry / f"{name}.json").write_text(
                json.dumps(_watch_wrapper(self.now))
            )
        streams = {
            "toolbelt-telemetry/events.jsonl": [
                {"tool": "rg", "ts": _iso(self.now)},
                {"tool": "fd", "ts": _iso(self.now - timedelta(minutes=1))},
            ],
            "turn-audit/events.jsonl": [
                {"action": "turn_started", "ts": _iso(self.now)},
                {"action": "midturn_degraded", "ts": _iso(self.now)},
            ],
            "ccr-flag-watch/events.jsonl": [{"ts": _iso(self.now)}],
        }
        for relative_path, records in streams.items():
            path = self.state_root / relative_path
            path.parent.mkdir(parents=True)
            path.write_text("\n".join(json.dumps(record) for record in records) + "\n")
        quota_path = self.repo_root / "build/reports/zai-quota-watch/latest.json"
        quota_path.parent.mkdir(parents=True)
        quota = dict(FRESH_QUOTA)
        quota["captured_at"] = int(self.now.timestamp() * 1000)
        quota["end_time"] = quota["captured_at"] + 3_600_000
        quota["weekly_end_time"] = quota["captured_at"] + 10_800_000
        quota_path.write_text(json.dumps(quota))

    def _collect(self) -> dict[str, Any]:
        return hub.collect_snapshot(
            ccr_root=self.ccr_root,
            state_root=self.state_root,
            repo_root=self.repo_root,
            now=self.now,
            listener_base_urls=self.listener_base_urls,
            live_probes=True,
            listener_timeout_seconds=2.0,
            minimax_usage_json=self.base / "minimax-usage.json",
            minimax_status_json=self.base / "minimax-status.json",
        )

    def _finding_ids(self, snapshot: dict[str, Any]) -> list[str]:
        return [item["id"] for item in snapshot["findings"]]

    def _run_main(self, *arguments: str) -> tuple[int, str]:
        output = StringIO()
        with redirect_stdout(output):
            code = hub.main(list(arguments))
        return code, output.getvalue()

    def _check_arguments(self) -> list[str]:
        return [
            "--check",
            "--no-live-probes",
            "--repo-root",
            str(self.repo_root),
            "--ccr-root",
            str(self.ccr_root),
            "--state-root",
            str(self.state_root),
            "--minimax-usage-json",
            str(self.base / "minimax-usage.json"),
            "--minimax-status-json",
            str(self.base / "minimax-status.json"),
            "--watch-max-age-seconds",
            "3600",
            "--jsonl-max-age-seconds",
            "86400",
        ]

    def test_healthy_full_snapshot_is_quiet(self) -> None:
        self._write_configs()
        self._write_fresh_telemetry()
        snapshot = self._collect()
        self.assertEqual(self._finding_ids(snapshot), [])
        self.assertIs(snapshot["ok"], True)
        self.assertTrue(snapshot["listeners"])
        self.assertTrue(
            all(item["reachable"] is True for item in snapshot["listeners"])
        )
        self.assertEqual(snapshot["listeners"][0]["usage"], {})
        self.assertEqual(snapshot["listeners"][0]["throughput"], [])
        capabilities = snapshot["dynamic_capabilities"]["configs"]["config.json"]
        self.assertEqual(capabilities["omitted"], [])

    def test_usage_and_throughput_accept_both_shapes(self) -> None:
        self._write_configs()
        self._write_fresh_telemetry()
        self.routes["/v1/usage"] = [{"lane": "main"}]
        self.routes["/v1/throughput"] = {}
        snapshot = self._collect()
        self.assertEqual(self._finding_ids(snapshot), [])
        self.assertEqual(snapshot["listeners"][0]["usage"], [{"lane": "main"}])
        self.assertEqual(snapshot["listeners"][0]["throughput"], {})

    def test_missing_dynamic_capabilities_are_errors(self) -> None:
        self._write_configs(capability_error=True)
        self._write_fresh_telemetry()
        snapshot = self._collect()
        self.assertIn("dynamic_capability_omitted", self._finding_ids(snapshot))
        omitted = snapshot["dynamic_capabilities"]["configs"]["config.json"]["omitted"]
        self.assertEqual(omitted, ["hedging", "stickySessions"])
        code, _ = self._run_main(*self._check_arguments())
        self.assertEqual(code, 1)

    def test_unhealthy_telemetry_watch_is_an_error(self) -> None:
        self._write_configs()
        self._write_fresh_telemetry()
        unhealthy = _watch_wrapper(self.now, ok=False)
        unhealthy["exit_code"] = 1
        (self.state_root / "telemetry-watch/harness-canary.json").write_text(
            json.dumps(unhealthy)
        )
        snapshot = self._collect()
        self.assertIn("telemetry_watch_unhealthy", self._finding_ids(snapshot))
        self.assertIs(snapshot["ok"], False)
        code, _ = self._run_main(*self._check_arguments())
        self.assertEqual(code, 1)

    def test_stale_watch_and_stale_turn_audit_are_flagged(self) -> None:
        self._write_configs()
        self._write_fresh_telemetry()
        stale_time = self.now - timedelta(seconds=7200)
        stale = _watch_wrapper(stale_time)
        (self.state_root / "telemetry-watch/harness-canary.json").write_text(
            json.dumps(stale)
        )
        turn_audit = self.state_root / "turn-audit/events.jsonl"
        stale_jsonl_time = self.now - timedelta(seconds=90000)
        turn_audit.write_text(
            json.dumps({"action": "turn_started", "ts": _iso(stale_jsonl_time)}) + "\n"
        )
        snapshot = self._collect()
        finding_ids = self._finding_ids(snapshot)
        self.assertIn("telemetry_watch_stale", finding_ids)
        self.assertIn("turn_audit_stale", finding_ids)
        self.assertIs(snapshot["ok"], False)
        code, _ = self._run_main(*self._check_arguments())
        self.assertEqual(code, 1)

    def test_listener_policy_mismatch_is_an_error(self) -> None:
        self._write_configs()
        self._write_fresh_telemetry()
        self.routes["/health?details=1"] = {
            "ok": True,
            "policy_sha256": "b" * 64,
            "build_sha": None,
        }
        snapshot = self._collect()
        self.assertIn("listener_policy_sha256_mismatch", self._finding_ids(snapshot))
        self.assertIs(snapshot["ok"], False)
        with mock.patch.object(hub, "collect_snapshot", return_value=snapshot):
            code, _ = self._run_main(*self._check_arguments())
        self.assertEqual(code, 1)

    def test_reset_card_margin_uses_card_and_weekly_clocks(self) -> None:
        self._write_configs()
        self._write_fresh_telemetry()
        now_ms = int(self.now.timestamp() * 1000)
        status_path = self.base / "minimax-status-positive.json"
        usage_path = self.base / "minimax-usage.json"
        quota_path = self.repo_root / "build/reports/zai-quota-watch/latest.json"
        status_path.write_text(
            json.dumps(
                {
                    "provider": "minimax",
                    "windows": [
                        {
                            "id": "five-hour",
                            "available": 1,
                            "expires_at": [now_ms + 4_000_000],
                        }
                    ],
                }
            )
        )
        usage_path.write_text(
            json.dumps(
                {
                    "provider": "minimax",
                    "entries": [
                        {
                            "id": "general/interval",
                            "remaining_percent": 90,
                            "window_end": now_ms + 3_000_000,
                        }
                    ],
                }
            )
        )
        quota_path.write_text(
            json.dumps(
                {
                    **FRESH_QUOTA,
                    "captured_at": now_ms,
                    "end_time": now_ms + 1_800_000,
                    "weekly_end_time": now_ms + 3_600_000,
                }
            )
        )
        snapshot = hub.collect_snapshot(
            ccr_root=self.ccr_root,
            state_root=self.state_root,
            repo_root=self.repo_root,
            now=self.now,
            listener_base_urls=self.listener_base_urls,
            live_probes=False,
            minimax_usage_json=usage_path,
            minimax_status_json=status_path,
        )
        cards = snapshot["quota_and_reset_cards"]["reset_cards"]
        self.assertEqual(
            cards,
            {
                "t_5h_hours": round(1_800_000 / hub.MS_PER_HOUR, 4),
                "t_weekly_hours": round(3_600_000 / hub.MS_PER_HOUR, 4),
                "t_card_hours": round(4_000_000 / hub.MS_PER_HOUR, 4),
                "card_margin_after_weekly_hours": round(
                    (4_000_000 - 3_600_000) / hub.MS_PER_HOUR, 4
                ),
            },
        )

        status_path.write_text(
            json.dumps(
                {
                    "provider": "minimax",
                    "windows": [
                        {
                            "id": "five-hour",
                            "available": 1,
                            "expires_at": [now_ms + 2_000_000],
                        }
                    ],
                }
            )
        )
        snapshot = hub.collect_snapshot(
            ccr_root=self.ccr_root,
            state_root=self.state_root,
            repo_root=self.repo_root,
            now=self.now,
            listener_base_urls=self.listener_base_urls,
            live_probes=False,
            minimax_usage_json=usage_path,
            minimax_status_json=status_path,
        )
        cards = snapshot["quota_and_reset_cards"]["reset_cards"]
        self.assertEqual(
            cards["card_margin_after_weekly_hours"],
            round((2_000_000 - 3_600_000) / hub.MS_PER_HOUR, 4),
        )

    def test_turn_audit_midturn_degraded_ratio_counts_exact_action(self) -> None:
        self._write_configs()
        self._write_fresh_telemetry()
        stream = self.state_root / "turn-audit/events.jsonl"
        records = [
            {"action": "turn_started", "ts": _iso(self.now)},
            {"action": "midturn_degraded", "ts": _iso(self.now)},
            {"action": "midturn_degraded", "ts": _iso(self.now)},
            {"action": "midturn_degraded_legacy", "ts": _iso(self.now)},
        ]
        stream.write_text("\n".join(json.dumps(record) for record in records) + "\n")
        snapshot = self._collect()
        turn_audit = snapshot["external_telemetry"]["streams"]["turn_audit"]
        self.assertEqual(turn_audit["midturn_degraded_count"], 2)
        self.assertEqual(turn_audit["midturn_degraded_ratio"], 2 / 4)

    def test_write_report_writes_json_snapshot(self) -> None:
        self._write_configs()
        self._write_fresh_telemetry()
        report_path = self.base / "reports/telemetry-hub/latest.json"
        code, _ = self._run_main(
            *self._check_arguments(),
            "--write-report",
            str(report_path),
        )
        self.assertEqual(code, 0)
        report = json.loads(report_path.read_text())
        self.assertEqual(report["schema"], hub.SCHEMA)
        self.assertIn("listeners", report)
        self.assertIn("dynamic_capabilities", report)
        self.assertIn("quota_and_reset_cards", report)
        self.assertIn("external_telemetry", report)
        self.assertIn("findings", report)
        self.assertIn("ok", report)


if __name__ == "__main__":
    unittest.main()
