#!/usr/bin/env python3
"""Unit tests for ccr_crash_watch parsing, grouping, and safety."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import ccr_crash_watch


def write_ips(path: Path, coalition: str, frame: str) -> None:
    header = {"app_name": "Python", "timestamp": "2026-11-29 18:00:43.00 -0800"}
    body = {
        "procName": "Python",
        "procPath": "/opt/homebrew/Python.framework/Versions/3.14/Python",
        "coalitionName": coalition,
        "parentProc": "python",
        "exception": {"type": "EXC_CRASH", "signal": "SIGABRT"},
        "termination": {"indicator": "Abort trap: 6"},
        "faultingThread": 0,
        "threads": [{"frames": [{"symbol": "abort"}, {"symbol": frame}]}],
        "usedImages": [{"path": "/Users/USER/x/libmlx.dylib"}],
    }
    path.write_text(json.dumps(header) + "\n" + json.dumps(body))


class CrashWatchTests(unittest.TestCase):
    def setUp(self):
        self._temporary = tempfile.TemporaryDirectory()
        self.root = Path(self._temporary.name)
        self.reports = self.root / "reports"
        self.reports.mkdir()
        self.state = self.root / "state"
        patches = [
            mock.patch.object(ccr_crash_watch, "STATE", self.state),
            mock.patch.object(ccr_crash_watch, "DOCS", self.state / "docs"),
            mock.patch.object(ccr_crash_watch, "SEEN", self.state / "seen.json"),
            mock.patch.object(ccr_crash_watch, "AUDIT", self.state / "audit.jsonl"),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        self.addCleanup(self._temporary.cleanup)

    def test_signature_prefers_the_mlx_frame(self):
        write_ips(self.reports / "Python-a.ips", "com.kearm.demo", "mlx::core::metal::Device::Device()")
        record = ccr_crash_watch.load_ips(self.reports / "Python-a.ips")
        self.assertEqual(record["top_frame"], "mlx::core::metal::Device::Device()")
        self.assertIn("mlx::core::metal::Device::Device", ccr_crash_watch.signature(record))

    def test_scan_groups_and_writes_documents(self):
        write_ips(self.reports / "Python-a.ips", "com.kearm.demo", "mlx::core::metal::Device::Device()")
        write_ips(self.reports / "Python-b.ips", "com.kearm.demo", "mlx::core::metal::Device::Device()")
        result = ccr_crash_watch.scan(self.reports)
        self.assertEqual(result["fresh_reports"], 2)
        self.assertEqual(len(result["signatures"]), 1)
        entry = next(iter(result["signatures"].values()))
        self.assertEqual(entry["count"], 2)
        document = Path(entry["doc"])
        self.assertTrue(document.exists())
        text = document.read_text()
        self.assertIn("Count: 2", text)
        self.assertIn("mlx::core::metal::Device::Device()", text)
        self.assertIn("com.kearm.demo", text)

    def test_scan_is_idempotent(self):
        write_ips(self.reports / "Python-a.ips", "com.kearm.demo", "mlx::core::metal::Device::Device()")
        first = ccr_crash_watch.scan(self.reports)
        second = ccr_crash_watch.scan(self.reports)
        self.assertEqual(first["fresh_reports"], 1)
        self.assertEqual(second["fresh_reports"], 0)

    def test_launch_refuses_without_yes(self):
        with self.assertRaises(SystemExit):
            ccr_crash_watch.launch_triage(self.root / "doc.md", yes=False)


if __name__ == "__main__":
    unittest.main()
