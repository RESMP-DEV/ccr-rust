#!/usr/bin/env python3
"""Unit tests for ccr_anomaly predicates and the park fix."""

from __future__ import annotations

import json
import sqlite3
import tempfile
import unittest
from pathlib import Path
from unittest import mock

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


if __name__ == "__main__":
    unittest.main()
