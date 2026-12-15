#!/usr/bin/env python3
"""Unit tests for ccr_anomaly predicates and the park fix."""

from __future__ import annotations

import json
import sqlite3
import subprocess
import sys
import tempfile
import unittest
import urllib.error
from datetime import datetime, timezone
from email.message import Message
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import ccr_anomaly


class ListenerPredicateTests(unittest.TestCase):
    def test_down_listener_is_critical(self):
        listeners = {"ocr": {"port": 3458, "health_status": None, "healthy": False}}
        findings = ccr_anomaly.evaluate_listeners(listeners)
        self.assertEqual(len(findings), 1)
        self.assertEqual(findings[0]["id"], "listener_down")
        self.assertEqual(findings[0]["severity"], "critical")
        self.assertEqual(findings[0]["fix"], "restart-wedged-listener")

    def test_healthy_listeners_are_quiet(self):
        listeners = {"ocr": {"port": 3458, "health_status": 200, "healthy": True}}
        self.assertEqual(ccr_anomaly.evaluate_listeners(listeners), [])


class QueuePredicateTests(unittest.TestCase):
    def test_overdue_running_row_is_flagged(self):
        now = 1_000_000
        queue = {
            "running": [
                {"repo": "o/r", "pr": 1, "profile": "p", "claimed_at": now - 4000}
            ],
            "pending": [],
        }
        findings = ccr_anomaly.evaluate_queue(queue, now=now)
        self.assertEqual([f["id"] for f in findings], ["queue_runner_overdue"])
        self.assertEqual(findings[0]["fix"], "park-runaway-queue")

    def test_three_pending_rows_past_retry_form_a_loop(self):
        now = 1_000_000
        rows = [
            {"repo": "o/r", "pr": 7, "profile": "p", "retry_at": now - 10}
            for _ in range(3)
        ]
        findings = ccr_anomaly.evaluate_queue({"running": [], "pending": rows}, now=now)
        self.assertEqual([f["id"] for f in findings], ["queue_retry_loop"])

    def test_two_pending_rows_are_not_a_loop(self):
        now = 1_000_000
        rows = [
            {"repo": "o/r", "pr": 7, "profile": "p", "retry_at": now - 10}
            for _ in range(2)
        ]
        self.assertEqual(
            ccr_anomaly.evaluate_queue({"running": [], "pending": rows}, now=now), []
        )


class GuardAndQuotaTests(unittest.TestCase):
    def test_stale_ledger_is_flagged(self):
        guards = {"watch": {"interval": 120, "age_seconds": 1000, "fresh": False}}
        findings = ccr_anomaly.evaluate_guards(guards)
        self.assertEqual([f["id"] for f in findings], ["guard_ledger_stale"])

    def test_quota_outpacing_the_window_clock_is_flagged(self):
        now = 1_000_000
        quota = {"remaining_percent": 50.0, "window_end": (now + 4 * 3600) * 1000}
        findings = ccr_anomaly.evaluate_quota(quota, now=now)
        self.assertEqual([f["id"] for f in findings], ["quota_outpacing_window"])

    def test_quota_tracking_the_window_clock_is_quiet(self):
        now = 1_000_000
        quota = {"remaining_percent": 60.0, "window_end": (now + 3 * 3600) * 1000}
        self.assertEqual(ccr_anomaly.evaluate_quota(quota, now=now), [])


class OutOfDistributionTests(unittest.TestCase):
    def test_lane_above_recorded_maximum_is_flagged(self):
        baseline = {"ocr": {4: 418, 5: 224}}
        findings = ccr_anomaly.evaluate_lane_ood({"ocr": 500}, baseline, hour=4)
        self.assertEqual([f["id"] for f in findings], ["lane_rate_out_of_distribution"])
        self.assertIn("recorded maximum of 418", findings[0]["detail"])

    def test_lane_within_recorded_maximum_is_quiet(self):
        baseline = {"ocr": {4: 418}}
        self.assertEqual(
            ccr_anomaly.evaluate_lane_ood({"ocr": 300}, baseline, hour=4), []
        )

    def test_lane_without_history_is_not_judged(self):
        self.assertEqual(ccr_anomaly.evaluate_lane_ood({"ocr": 9000}, {}, hour=4), [])

    def test_quota_burn_above_recorded_maximum_is_flagged(self):
        baseline = {4: [12.0, 18.0, 25.0]}
        findings = ccr_anomaly.evaluate_quota_ood(40.0, baseline, hour=4)
        self.assertEqual(
            [f["id"] for f in findings], ["quota_burn_out_of_distribution"]
        )

    def test_quota_burn_within_recorded_maximum_is_quiet(self):
        self.assertEqual(
            ccr_anomaly.evaluate_quota_ood(10.0, {4: [12.0, 18.0]}, hour=4), []
        )


class ParkFixTests(unittest.TestCase):
    def setUp(self):
        self._temporary = tempfile.TemporaryDirectory()
        self.root = Path(self._temporary.name)
        self.db = self.root / "queue.sqlite3"
        conn = sqlite3.connect(self.db)
        conn.execute(
            "CREATE TABLE jobs (repo TEXT, pr INTEGER, profile TEXT, status TEXT, "
            "generation INTEGER, retry_at INTEGER, claimed_at INTEGER, claimed_slot INTEGER)"
        )
        conn.execute("INSERT INTO jobs VALUES ('o/r', 7, 'p', 'running', 1, 0, 123, 0)")
        conn.execute(
            "INSERT INTO jobs VALUES ('o/r', 8, 'p', 'pending', 1, 999, NULL, NULL)"
        )
        conn.commit()
        conn.close()
        self._patches = [
            mock.patch.object(ccr_anomaly, "QUEUE_DB", self.db),
            mock.patch.object(ccr_anomaly, "STATE", self.root / "state"),
            mock.patch.object(ccr_anomaly, "AUDIT", self.root / "state/audit.jsonl"),
        ]
        for patch in self._patches:
            patch.start()
            self.addCleanup(patch.stop)

    def tearDown(self):
        self._temporary.cleanup()

    def test_park_requires_yes(self):
        with self.assertRaises(SystemExit):
            ccr_anomaly.park_runaway_queue("o/r", 7, "p", yes=False)

    def test_park_parks_only_the_named_rows_and_audits(self):
        result = ccr_anomaly.park_runaway_queue("o/r", 7, "p", yes=True)
        self.assertEqual(result["changed"], 1)
        self.assertTrue(Path(result["backup"]).exists())
        conn = sqlite3.connect(self.db)
        rows = dict(conn.execute("SELECT pr, status FROM jobs"))
        conn.close()
        self.assertEqual(rows, {7: "idle", 8: "pending"})
        audit = json.loads(
            (self.root / "state/audit.jsonl").read_text().splitlines()[-1]
        )
        self.assertEqual(audit["event"], "park_runaway_queue")
        self.assertEqual(audit["changed"], 1)

    def test_park_uses_online_backup_on_open_wal_database(self):
        writer = sqlite3.connect(self.db)
        writer.execute("PRAGMA journal_mode=WAL")
        writer.execute(
            "INSERT INTO jobs VALUES ('o/r', 9, 'p', 'pending', 1, 555, NULL, NULL)"
        )
        writer.commit()
        try:
            result = ccr_anomaly.park_runaway_queue("o/r", 7, "p", yes=True)
        finally:
            writer.close()
        backup_conn = sqlite3.connect(result["backup"])
        try:
            check = backup_conn.execute("PRAGMA integrity_check").fetchone()
            self.assertEqual(check, ("ok",))
            backup_rows = dict(backup_conn.execute("SELECT pr, status FROM jobs"))
        finally:
            backup_conn.close()
        # Backup captured the WAL-resident row 9 and pre-mutation row 7 state.
        self.assertEqual(backup_rows, {7: "running", 8: "pending", 9: "pending"})


class CapacityTests(unittest.TestCase):
    """A dead seat must be reported, not counted as a healthy one."""

    def test_refused_registered_not_routed_provider_is_flagged(self):
        seats = [
            {
                "name": "local35",
                "api_base_url": "http://127.0.0.1:8082/v1",
                "restore_condition": "restore once the probe is fixed",
                "local": True,
                "probe": {"reachable": False, "refused": True},
            }
        ]
        findings = ccr_anomaly.evaluate_capacity(seats, {})
        self.assertEqual(
            [f["id"] for f in findings],
            ["capacity_provider_endpoint_refused"],
        )
        self.assertEqual(findings[0]["capacity"], "unavailable")
        self.assertEqual(findings[0]["provider"], "local35")
        self.assertIn(
            "Restore condition: restore once the probe is fixed", findings[0]["detail"]
        )

    def test_reachable_registered_not_routed_provider_is_quiet(self):
        seats = [
            {
                "name": "local35",
                "api_base_url": "http://127.0.0.1:8082/v1",
                "restore_condition": "restore once the probe is fixed",
                "local": True,
                "probe": {"reachable": True, "refused": False},
            }
        ]
        self.assertEqual(ccr_anomaly.evaluate_capacity(seats, {}), [])

    def test_continuously_rate_limited_tier_is_flagged(self):
        outcomes = {
            "zai-alt": {
                "attempts": 180,
                "successes": 0,
                "rate_limits": 133,
                "failures": 0,
                "last_success": None,
                "outcomes_after_last_success": 133,
                "all_rate_limited": True,
            }
        }
        findings = ccr_anomaly.evaluate_capacity([], outcomes)
        self.assertEqual(
            [f["id"] for f in findings],
            ["capacity_tier_continuously_rate_limited"],
        )
        self.assertEqual(findings[0]["capacity"], "unavailable")
        self.assertEqual(findings[0]["provider"], "zai-alt")
        self.assertIn("133 rate limits", findings[0]["detail"])

    def test_all_non_429_failures_on_active_routed_tier_is_flagged(self):
        outcomes = {
            "gemini-api": {
                "attempts": 300,
                "successes": 0,
                "rate_limits": 0,
                "failures": 300,
                "last_success": None,
                "outcomes_after_last_success": 300,
                "all_rate_limited": False,
            }
        }
        findings = ccr_anomaly.evaluate_capacity(
            [], outcomes, routed_providers={"gemini-api"}
        )
        self.assertEqual([f["id"] for f in findings], ["capacity_tier_all_failures"])
        self.assertEqual(findings[0]["capacity"], "unavailable")
        self.assertEqual(findings[0]["provider"], "gemini-api")
        self.assertIn("300 failures", findings[0]["detail"])

    def test_all_non_429_failures_on_unrouted_tier_is_quiet(self):
        outcomes = {
            "local35": {
                "attempts": 300,
                "successes": 0,
                "rate_limits": 0,
                "failures": 300,
                "last_success": None,
                "outcomes_after_last_success": 300,
                "all_rate_limited": False,
            }
        }
        self.assertEqual(
            ccr_anomaly.evaluate_capacity([], outcomes, routed_providers={"zai"}), []
        )

    def test_retired_registered_not_routed_local35_is_quiet(self):
        seats = [
            {
                "name": "local35",
                "api_base_url": "http://127.0.0.1:8082/v1",
                "restore_condition": (
                    "retired 2026-12-09 by user direction; do not restore"
                ),
                "local": True,
                "probe": {"reachable": False, "refused": True},
            }
        ]
        self.assertEqual(ccr_anomaly.evaluate_capacity(seats, {}), [])

    def test_tier_with_a_recent_success_is_quiet(self):
        outcomes = {
            "zai": {
                "attempts": 5014,
                "successes": 3639,
                "rate_limits": 498,
                "failures": 11,
                "last_success": "2026-12-09T10:14:41.264872Z",
                "outcomes_after_last_success": 0,
                "all_rate_limited": False,
            }
        }
        self.assertEqual(ccr_anomaly.evaluate_capacity([], outcomes), [])

    def test_colored_router_log_yields_a_continuous_rate_limit(self):
        # The router writes colored stderr and the SGR codes sit inside the
        # line, around the tier name, so they have to be stripped before any
        # line is matched.
        lines = [
            "\x1b[2m2026-12-09T09:58:52.100000Z\x1b[0m \x1b[32m INFO\x1b[0m "
            "\x1b[2mccr_rust::router\x1b[0m\x1b[2m:\x1b[0m Trying "
            "zai-alt,glm-5.4 (zai-alt), attempt 1/1 sweep=0",
            "\x1b[2m2026-12-09T09:58:52.349258Z\x1b[0m \x1b[33m WARN\x1b[0m "
            "\x1b[2mccr_rust::ratelimit\x1b[0m\x1b[2m:\x1b[0m Rate limited, "
            "backing off tier=\x1b[2mzai-alt\x1b[0m,glm-5.4 backoff_secs=60 "
            "consecutive=73 starved=true retry_after=None",
            "\x1b[2m2026-12-09T09:58:52.355114Z\x1b[0m \x1b[33m WARN\x1b[0m "
            "\x1b[2mccr_rust::router\x1b[0m\x1b[2m:\x1b[0m Rate limited on "
            "zai-alt attempt 1 (retry-after: None)",
        ]
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "service.stderr.log"
            log.write_text("\n".join(lines) + "\n", encoding="utf-8")
            with mock.patch.object(ccr_anomaly, "LANE_STDERR_LOGS", {"main": log}):
                outcomes = ccr_anomaly.collect_provider_outcomes()
        self.assertEqual(outcomes["zai-alt"]["attempts"], 1)
        self.assertEqual(outcomes["zai-alt"]["rate_limits"], 1)
        self.assertTrue(outcomes["zai-alt"]["all_rate_limited"])

    def test_a_success_after_a_rate_limit_clears_the_continued_state(self):
        lines = [
            "2026-12-09T09:58:52.349258Z  WARN ccr_rust::ratelimit: Rate limited,"
            " backing off tier=zai-alt,glm-5.4 backoff_secs=60 consecutive=73",
            "2026-12-09T09:59:02.100000Z  INFO ccr_rust::router: Success on "
            "zai-alt after 1.50s (attempt 1.504s)",
        ]
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "service.stderr.log"
            log.write_text("\n".join(lines) + "\n", encoding="utf-8")
            with mock.patch.object(ccr_anomaly, "LANE_STDERR_LOGS", {"main": log}):
                outcomes = ccr_anomaly.collect_provider_outcomes()
        self.assertFalse(outcomes["zai-alt"]["all_rate_limited"])
        self.assertEqual(outcomes["zai-alt"]["outcomes_after_last_success"], 0)

    def test_a_refused_connection_is_classified_as_refused(self):
        refused = urllib.error.URLError(ConnectionRefusedError(111, "refused"))
        with mock.patch.object(
            ccr_anomaly.urllib.request, "urlopen", side_effect=refused
        ):
            probe = ccr_anomaly.probe_endpoint("http://127.0.0.1:8082/v1")
        self.assertFalse(probe["reachable"])
        self.assertTrue(probe["refused"])

    def test_an_answered_endpoint_is_not_a_refusal(self):
        with mock.patch.object(
            ccr_anomaly.urllib.request,
            "urlopen",
            side_effect=urllib.error.HTTPError(
                "http://127.0.0.1:8082/v1", 404, "Not Found", Message(), None
            ),
        ):
            probe = ccr_anomaly.probe_endpoint("http://127.0.0.1:8082/v1")
        self.assertTrue(probe["reachable"])
        self.assertFalse(probe["refused"])

    def test_single_rate_limit_is_quiet_and_streak_detail_excludes_old_hits(self):
        single = {
            "zai": {
                "attempts": 10,
                "successes": 2,
                "rate_limits": 1,
                "failures": 0,
                "last_success": "2026-12-09T10:00:00Z",
                "outcomes_after_last_success": 1,
                "all_rate_limited": True,
            }
        }
        self.assertEqual(ccr_anomaly.evaluate_capacity([], single), [])

        streak = {
            "zai": {
                "attempts": 50,
                "successes": 40,
                "rate_limits": 25,
                "failures": 0,
                "last_success": "2026-12-09T10:00:00Z",
                "outcomes_after_last_success": 4,
                "all_rate_limited": True,
            }
        }
        findings = ccr_anomaly.evaluate_capacity([], streak)
        self.assertEqual(len(findings), 1)
        self.assertIn("4 consecutive rate limits", findings[0]["detail"])
        self.assertNotIn("25", findings[0]["detail"])


class LaneRateAndTriageTests(unittest.TestCase):
    def test_malformed_token_audit_payload_degrades_gracefully(self):
        now_iso = datetime.now(timezone.utc).isoformat()

        class FakeResponse:
            def __init__(self, payload: object) -> None:
                self._raw = json.dumps(payload).encode("utf-8")

            def __enter__(self) -> FakeResponse:
                return self

            def __exit__(self, *args: object) -> None:
                return None

            def read(self) -> bytes:
                return self._raw

        payloads = {
            3456: {"unexpected": "envelope"},
            3457: "not-a-list",
            3458: [
                "not-a-dict",
                {"tier": "zai", "timestamp": now_iso},
                {"tier": "gemini-api", "timestamp": now_iso},
                {"tier": "zai", "timestamp": 123},
            ],
            3461: [{"tier": "zai", "timestamp": now_iso}],
        }

        def fake_urlopen(url: str, timeout: float = 6) -> FakeResponse:
            for port, body in payloads.items():
                if f":{port}/" in url:
                    return FakeResponse(body)
            raise AssertionError(f"unexpected url: {url}")

        with mock.patch.object(
            ccr_anomaly.urllib.request, "urlopen", side_effect=fake_urlopen
        ):
            rates = ccr_anomaly.collect_lane_rates()
        self.assertEqual(rates, {"ocr": 2, "auth": 1})

    def test_launch_triage_uses_documented_entrypoint_and_audits_failures(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            brief = root / "brief.txt"
            brief.write_text("inspect logs", encoding="utf-8")
            with (
                mock.patch.object(ccr_anomaly, "STATE", root / "state"),
                mock.patch.object(ccr_anomaly, "AUDIT", root / "state/audit.jsonl"),
                mock.patch.object(
                    ccr_anomaly.subprocess,
                    "run",
                    side_effect=FileNotFoundError("codex-ccr-worker not found"),
                ) as run_mock,
            ):
                result = ccr_anomaly.launch_triage(brief, root, "deep", yes=True)
            self.assertIsNone(result["exit_code"])
            self.assertIn("FileNotFoundError", result["error"])
            self.assertEqual(run_mock.call_args.args[0][0], "codex-ccr-worker")
            self.assertGreaterEqual(run_mock.call_args.kwargs["timeout"], 3600)
            audit_line = json.loads(
                (root / "state/audit.jsonl").read_text().splitlines()[-1]
            )
            self.assertEqual(audit_line["event"], "launch_triage")
            self.assertIsNone(audit_line["exit_code"])
            self.assertIn("FileNotFoundError", audit_line["error"])

            with (
                mock.patch.object(ccr_anomaly, "STATE", root / "state"),
                mock.patch.object(ccr_anomaly, "AUDIT", root / "state/audit.jsonl"),
                mock.patch.object(
                    ccr_anomaly.subprocess,
                    "run",
                    side_effect=subprocess.TimeoutExpired("codex-ccr-worker", 930),
                ),
            ):
                timeout_result = ccr_anomaly.launch_triage(
                    brief, root, "quick", yes=True
                )
            self.assertIsNone(timeout_result["exit_code"])
            self.assertIn("TimeoutExpired", timeout_result["error"])


class OpenRabbitRegistrationTests(unittest.TestCase):
    """OpenRabbit is registered without disturbing the ocr lanes."""

    def test_openrabbit_listener_is_registered_with_its_health_path(self):
        self.assertEqual(ccr_anomaly.LISTENERS["openrabbit"], 8791)
        self.assertEqual(ccr_anomaly.HEALTH_PATHS[8791], "/healthz")

    def test_ocr_and_ocr_webhook_stay_registered(self):
        self.assertEqual(ccr_anomaly.LISTENERS["ocr"], 3458)
        self.assertEqual(ccr_anomaly.HEALTH_PATHS[3458], "/health")
        self.assertEqual(ccr_anomaly.HEALTH_PATHS[8787], "/healthz")

    def test_openrabbit_is_allowlisted_for_restart(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            with (
                mock.patch.object(ccr_anomaly, "STATE", root / "state"),
                mock.patch.object(ccr_anomaly, "AUDIT", root / "state/audit.jsonl"),
                mock.patch.object(ccr_anomaly.subprocess, "run") as run_mock,
            ):
                run_mock.return_value = subprocess.CompletedProcess([], 0, "", "")
                ccr_anomaly.restart_listener("openrabbit", yes=True)
        self.assertEqual(
            run_mock.call_args.args[0],
            ["ccr-service-restart", "openrabbit", "--wait", "5m"],
        )

    def test_unknown_service_is_still_refused(self):
        with self.assertRaises(SystemExit):
            ccr_anomaly.restart_listener("not-a-service", yes=True)

    def test_collect_listeners_reports_openrabbit(self):
        def fake_status(url: str, timeout: float = 3.0) -> int:
            if ":8791/healthz" in url:
                return 200
            if ":3458/health" in url:
                return 200
            if ":8787/healthz" in url:
                return 200
            return None

        with mock.patch.object(ccr_anomaly, "http_status", side_effect=fake_status):
            listeners = ccr_anomaly.collect_listeners()
        self.assertTrue(listeners["openrabbit"]["healthy"])
        self.assertEqual(listeners["openrabbit"]["port"], 8791)
        self.assertTrue(listeners["ocr"]["healthy"])
        self.assertTrue(listeners["ocr-webhook"]["healthy"])

    def test_token_audit_probe_skips_the_openrabbit_lane(self):
        self.assertNotIn("openrabbit", ccr_anomaly.TOKEN_AUDIT_LISTENERS)
        self.assertIn("ocr", ccr_anomaly.TOKEN_AUDIT_LISTENERS)


class OpenRabbitQueueTests(unittest.TestCase):
    """The OpenRabbit queue is inspected read-only and degrades gracefully."""

    def setUp(self):
        self._temporary = tempfile.TemporaryDirectory()
        self.root = Path(self._temporary.name)
        self.db = self.root / "openrabbit.sqlite3"
        conn = sqlite3.connect(self.db)
        conn.execute(
            "CREATE TABLE jobs (repo TEXT, pr INTEGER, kind TEXT, status TEXT, "
            "generation INTEGER, attempts INTEGER, retry_at INTEGER, "
            "claimed_at INTEGER, run_token TEXT)"
        )
        conn.execute(
            "INSERT INTO jobs VALUES ('o/r', 7, 'review', 'running', 1, 1, 0, 123, 't')"
        )
        conn.execute(
            "INSERT INTO jobs VALUES ('o/r', 8, 'review', 'queued', 1, 2, 999, NULL, NULL)"
        )
        conn.execute(
            "INSERT INTO jobs VALUES ('o/r', 9, 'command', 'done', 1, 1, 0, NULL, NULL)"
        )
        conn.commit()
        conn.close()
        self.addCleanup(self._temporary.cleanup)

    def test_openrabbit_queue_rows_are_normalized(self):
        queue = ccr_anomaly.collect_openrabbit_queue(self.db)
        self.assertTrue(queue["exists"])
        self.assertEqual(queue["counts"], {"running": 1, "queued": 1, "done": 1})
        self.assertEqual(queue["running"][0]["repo"], "o/r")
        self.assertEqual(queue["running"][0]["profile"], "review")
        self.assertEqual(queue["pending"][0]["pr"], 8)
        self.assertEqual(queue["pending"][0]["profile"], "review")

    def test_openrabbit_queue_findings_use_the_shared_predicate(self):
        now = 1_000_000
        queue = ccr_anomaly.collect_openrabbit_queue(self.db)
        queue["running"][0]["claimed_at"] = now - 4000
        findings = ccr_anomaly.evaluate_queue(queue, now=now)
        self.assertIn("queue_runner_overdue", [f["id"] for f in findings])

    def test_missing_openrabbit_database_is_absent_not_an_error(self):
        queue = ccr_anomaly.collect_openrabbit_queue(self.root / "missing.sqlite3")
        self.assertFalse(queue["exists"])
        self.assertEqual(queue["running"], [])
        self.assertEqual(queue["pending"], [])
        self.assertNotIn("error", queue)

    def test_retired_openrabbit_schema_degrades_without_raising(self):
        retired = self.root / "retired.sqlite3"
        conn = sqlite3.connect(retired)
        conn.execute("CREATE TABLE unrelated (id INTEGER)")
        conn.commit()
        conn.close()
        queue = ccr_anomaly.collect_openrabbit_queue(retired)
        self.assertTrue(queue["exists"])
        self.assertEqual(queue["running"], [])
        self.assertIn("error", queue)

    def test_retired_ocr_poller_queue_degrades_without_raising(self):
        retired = self.root / "retired-ocr.sqlite3"
        conn = sqlite3.connect(retired)
        conn.execute("CREATE TABLE unrelated (id INTEGER)")
        conn.commit()
        conn.close()
        queue = ccr_anomaly.collect_queue(retired)
        self.assertTrue(queue["exists"])
        self.assertEqual(queue["running"], [])
        self.assertIn("error", queue)

    def test_collect_queues_reports_both_lanes(self):
        with (
            mock.patch.object(ccr_anomaly, "QUEUE_DB", self.root / "absent.sqlite3"),
            mock.patch.object(ccr_anomaly, "OPENRABBIT_DB", self.db),
        ):
            queues = ccr_anomaly.collect_queues()
        self.assertEqual(set(queues), {"ocr-poller", "openrabbit"})
        self.assertFalse(queues["ocr-poller"]["exists"])
        self.assertTrue(queues["openrabbit"]["exists"])

    def test_scan_emits_queue_unreadable_finding_on_sqlite_error(self):
        broken_queues = {
            "ocr-poller": {"exists": False, "running": [], "pending": [], "counts": {}},
            "openrabbit": {
                "exists": True,
                "running": [],
                "pending": [],
                "counts": {},
                "error": "OperationalError: database is locked",
            },
        }
        with (
            mock.patch.object(ccr_anomaly, "collect_listeners", return_value={}),
            mock.patch.object(ccr_anomaly, "collect_queues", return_value=broken_queues),
            mock.patch.object(ccr_anomaly, "collect_guards", return_value={}),
            mock.patch.object(ccr_anomaly, "collect_quota", return_value={}),
            mock.patch.object(ccr_anomaly, "collect_lane_rates", return_value={}),
            mock.patch.object(ccr_anomaly, "load_served_baseline", return_value={}),
            mock.patch.object(ccr_anomaly, "load_quota_baseline", return_value={}),
            mock.patch.object(ccr_anomaly, "collect_capacity_seats", return_value=[]),
            mock.patch.object(ccr_anomaly, "collect_provider_outcomes", return_value={}),
            mock.patch.object(ccr_anomaly, "current_hour_quota_delta", return_value={}),
        ):
            result = ccr_anomaly.scan()
        unreadable = [
            f for f in result["findings"] if f.get("id") == "queue_unreadable"
        ]
        self.assertEqual(len(unreadable), 1)
        self.assertEqual(unreadable[0]["lane"], "openrabbit")
        self.assertEqual(unreadable[0]["severity"], "high")
        self.assertEqual(unreadable[0]["fix"], "launch-triage")

    def test_park_runaway_queue_supports_openrabbit_db_and_kind_column(self):
        with (
            mock.patch.object(ccr_anomaly, "OPENRABBIT_DB", self.db),
            mock.patch.object(ccr_anomaly, "STATE", self.root / "state"),
            mock.patch.object(ccr_anomaly, "AUDIT", self.root / "state/audit.jsonl"),
        ):
            res = ccr_anomaly.park_runaway_queue(
                "o/r", 7, "review", yes=True, queue="openrabbit"
            )
        self.assertEqual(res["changed"], 1)
        self.assertEqual(res["queue"], "openrabbit")
        conn = sqlite3.connect(self.db)
        row = conn.execute(
            "SELECT status, retry_at, claimed_at, run_token FROM jobs WHERE repo='o/r' AND pr=7 AND kind='review'"
        ).fetchone()
        conn.close()
        self.assertEqual(row, ("dead", 0, None, None))


if __name__ == "__main__":
    unittest.main()
