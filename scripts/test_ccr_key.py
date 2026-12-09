#!/usr/bin/env python3
"""Unit tests for the ccr-key credential CLI.

Every test runs against a temporary HOME, a temporary policy root, and a
temporary credential file, so the deployed credentials are never read or
written by the suite.
"""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
import stat
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import ccr_key

SLOT = "CCR_ZAI_API_KEY"
SAMPLE = "unit-test-sample-value-0001"
REPLACEMENT = "unit-test-replacement-value-02"


def digest(value: str) -> str:
    """The digest prefix the CLI is expected to print."""
    return hashlib.sha256(value.encode("utf-8")).hexdigest()[:12]


class KeyCliTestCase(unittest.TestCase):
    """Shared fixture: an isolated HOME, policy root, and credential file."""

    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.home = Path(temporary.name)
        self.root = self.home / ".claude-code-router"
        self.root.mkdir(mode=0o700)
        self.credentials = self.root / "runtime-credentials.json"
        self.ledger = self.root / "credential-rotations.jsonl"
        self.bin_dir = self.home / "bin"
        self.bin_dir.mkdir(mode=0o700)
        environment = mock.patch.dict(
            os.environ,
            {
                "HOME": str(self.home),
                "CCR_POLICY_ROOT": str(self.root),
                "CCR_CREDENTIAL_FILE": str(self.credentials),
            },
        )
        environment.start()
        self.addCleanup(environment.stop)

    def run_cli(self, *argv: str, value: str = "") -> tuple[int, str, str]:
        """Run one subcommand with a patched hidden read; capture its output."""
        stdout = io.StringIO()
        stderr = io.StringIO()
        with mock.patch("getpass.getpass", return_value=value) as reader:
            with (
                contextlib.redirect_stdout(stdout),
                contextlib.redirect_stderr(stderr),
            ):
                code = ccr_key.main(list(argv))
        self.reader = reader
        return code, stdout.getvalue(), stderr.getvalue()

    def write_credentials(self, document: dict[str, str]) -> None:
        """Seed the credential file with a known slot map.

        The file is chmod'ed to 0600 after writing: a plain write inherits the
        process umask, and a fixture that stands in for a private credential
        file must not depend on the umask of the machine running the suite.
        """
        self.credentials.write_text(
            json.dumps(document, indent=2) + "\n", encoding="utf-8"
        )
        self.credentials.chmod(0o600)

    def mode_of(self, path: Path) -> int:
        """Permission bits of one file."""
        return stat.S_IMODE(path.stat().st_mode)


class SetCommandTests(KeyCliTestCase):
    """`set` creates or replaces one slot without disturbing the others."""

    def test_set_creates_a_private_credential_file(self):
        code, stdout, stderr = self.run_cli("set", SLOT, value=SAMPLE)
        self.assertEqual(code, 0, stderr)
        self.assertTrue(self.credentials.is_file())
        self.assertEqual(self.mode_of(self.credentials), 0o600)
        stored = json.loads(self.credentials.read_text(encoding="utf-8"))
        self.assertEqual(stored, {SLOT: SAMPLE})
        self.assertIn(f"sha256={digest(SAMPLE)}", stdout)
        self.assertIn(f"length={len(SAMPLE)}", stdout)
        self.assertIn("mode=0600", stdout)
        self.assertIn(str(self.credentials), stdout)

    def test_set_preserves_unrelated_slots(self):
        self.write_credentials({"CCR_OTHER_API_KEY": "other-value", SLOT: "old-value"})
        code, _stdout, stderr = self.run_cli("set", SLOT, value=SAMPLE)
        self.assertEqual(code, 0, stderr)
        stored = json.loads(self.credentials.read_text(encoding="utf-8"))
        self.assertEqual(stored["CCR_OTHER_API_KEY"], "other-value")
        self.assertEqual(stored[SLOT], SAMPLE)

    def test_set_replaces_an_existing_value(self):
        self.write_credentials({SLOT: "old-value"})
        code, _stdout, stderr = self.run_cli("set", SLOT, value=SAMPLE)
        self.assertEqual(code, 0, stderr)
        stored = json.loads(self.credentials.read_text(encoding="utf-8"))
        self.assertEqual(stored, {SLOT: SAMPLE})

    def test_set_rejects_an_empty_value(self):
        code, _stdout, stderr = self.run_cli("set", SLOT, value="   ")
        self.assertNotEqual(code, 0)
        self.assertIn("empty value", stderr)
        self.assertFalse(self.credentials.exists())

    def test_set_rejects_an_invalid_slot_name(self):
        code, _stdout, stderr = self.run_cli("set", "../escape", value=SAMPLE)
        self.assertNotEqual(code, 0)
        self.assertIn("Invalid credential slot name", stderr)
        self.assertFalse(self.credentials.exists())

    def test_file_is_written_with_indent_two_and_a_trailing_newline(self):
        self.run_cli("set", SLOT, value=SAMPLE)
        text = self.credentials.read_text(encoding="utf-8")
        self.assertTrue(text.endswith("\n"))
        self.assertIn(f'\n  "{SLOT}": "{SAMPLE}"', text)

    def test_write_replaces_the_file_instead_of_truncating_it(self):
        self.write_credentials({SLOT: "old-value"})
        before = self.credentials.stat().st_ino
        self.run_cli("set", SLOT, value=SAMPLE)
        after = self.credentials.stat().st_ino
        self.assertNotEqual(before, after)

    def test_write_leaves_no_staging_file_behind(self):
        self.run_cli("set", SLOT, value=SAMPLE)
        staged = list(self.root.glob(".runtime-credentials.json.*"))
        self.assertEqual(staged, [])


class HiddenReadTests(KeyCliTestCase):
    """The value is read through getpass and never echoed."""

    def test_value_is_read_through_getpass(self):
        code, _stdout, stderr = self.run_cli("set", SLOT, value=SAMPLE)
        self.assertEqual(code, 0, stderr)
        self.reader.assert_called_once()
        prompt = self.reader.call_args.args[0]
        self.assertIn(SLOT, prompt)

    def test_value_never_appears_in_output_or_environment(self):
        code, stdout, stderr = self.run_cli("set", SLOT, value=SAMPLE)
        self.assertEqual(code, 0, stderr)
        self.assertNotIn(SAMPLE, stdout)
        self.assertNotIn(SAMPLE, stderr)
        self.assertNotIn(SAMPLE, sys.argv)
        self.assertNotIn(SAMPLE, " ".join(f"{k}={v}" for k, v in os.environ.items()))

    def test_hidden_read_is_not_observable_from_the_test(self):
        # getpass writes the prompt to the terminal and reads from it, so a
        # test cannot observe the echo; the guarantee under test is that the
        # value is only ever handled through the getpass call.
        with mock.patch("getpass.getpass", return_value=SAMPLE) as reader:
            self.assertEqual(ccr_key.read_secret("prompt: "), SAMPLE)
        reader.assert_called_once_with("prompt: ")


class ShowCommandTests(KeyCliTestCase):
    """`show` identifies a slot without revealing it."""

    def test_show_reports_digest_length_mode_and_path(self):
        self.write_credentials({SLOT: SAMPLE})
        code, stdout, stderr = self.run_cli("show", SLOT)
        self.assertEqual(code, 0, stderr)
        self.assertIn(f"slot={SLOT}", stdout)
        self.assertIn(f"sha256={digest(SAMPLE)}", stdout)
        self.assertIn(f"length={len(SAMPLE)}", stdout)
        self.assertIn("mode=0600", stdout)
        self.assertIn(str(self.credentials), stdout)
        self.assertNotIn(SAMPLE, stdout)

    def test_show_missing_slot_fails_without_printing_a_value(self):
        self.write_credentials({"CCR_OTHER_API_KEY": "other-value"})
        code, stdout, stderr = self.run_cli("show", SLOT)
        self.assertNotEqual(code, 0)
        self.assertIn(SLOT, stderr)
        self.assertEqual(stdout, "")
        self.assertNotIn("sha256=", stdout)


class RotateCommandTests(KeyCliTestCase):
    """`rotate` replaces a value, backs the file up, and records the ledger."""

    def test_rotate_requires_an_existing_value(self):
        self.write_credentials({"CCR_OTHER_API_KEY": "other-value"})
        before = self.credentials.read_bytes()
        code, _stdout, stderr = self.run_cli("rotate", SLOT, value=SAMPLE)
        self.assertNotEqual(code, 0)
        self.assertIn("No existing value", stderr)
        self.assertEqual(self.credentials.read_bytes(), before)
        self.assertEqual(list(self.root.glob("*.bak-*")), [])
        self.assertFalse(self.ledger.exists())

    def test_rotate_backs_up_the_prior_file_and_records_the_ledger(self):
        self.write_credentials({"CCR_OTHER_API_KEY": "other-value", SLOT: SAMPLE})
        code, _stdout, stderr = self.run_cli("rotate", SLOT, value=REPLACEMENT)
        self.assertEqual(code, 0, stderr)
        stored = json.loads(self.credentials.read_text(encoding="utf-8"))
        self.assertEqual(stored[SLOT], REPLACEMENT)
        self.assertEqual(stored["CCR_OTHER_API_KEY"], "other-value")

        backups = list(
            self.root.glob(f"runtime-credentials.json.bak-*-pre-{SLOT}-key-rotation")
        )
        self.assertEqual(len(backups), 1)
        backup = backups[0]
        self.assertEqual(self.mode_of(backup), 0o600)
        previous = json.loads(backup.read_text(encoding="utf-8"))
        self.assertEqual(previous[SLOT], SAMPLE)

        self.assertTrue(self.ledger.is_file())
        self.assertEqual(self.mode_of(self.ledger), 0o600)
        lines = self.ledger.read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(lines), 1)
        record = json.loads(lines[0])
        self.assertEqual(record["slot"], SLOT)
        self.assertEqual(record["old_sha256_prefix"], digest(SAMPLE))
        self.assertEqual(record["old_length"], len(SAMPLE))
        self.assertEqual(record["new_sha256_prefix"], digest(REPLACEMENT))
        self.assertEqual(record["new_length"], len(REPLACEMENT))
        # The ledger records the resolved path: macOS maps /var to
        # /private/var, and the backup is written beside the real file.
        self.assertEqual(os.path.realpath(record["backup"]), os.path.realpath(backup))
        self.assertNotIn(SAMPLE, lines[0])
        self.assertNotIn(REPLACEMENT, lines[0])

    def test_rotate_output_carries_no_secret(self):
        self.write_credentials({SLOT: SAMPLE})
        code, stdout, stderr = self.run_cli("rotate", SLOT, value=REPLACEMENT)
        self.assertEqual(code, 0, stderr)
        self.assertNotIn(SAMPLE, stdout)
        self.assertNotIn(REPLACEMENT, stdout)
        self.assertNotIn(SAMPLE, stderr)
        self.assertNotIn(REPLACEMENT, stderr)


class SlotsCommandTests(KeyCliTestCase):
    """`slots` reports the references the consumer configs require."""

    def write_consumers(self) -> None:
        """Seed the four consumer configs and the shared policy file."""
        (self.root / "config.json").write_text(
            json.dumps({"api_key": "${CCR_ZAI_API_KEY}"}) + "\n", encoding="utf-8"
        )
        (self.root / "config-auth.json").write_text(
            json.dumps({"a": "${CCR_ZAI_API_KEY}", "b": "${CCR_MINIMAX_API_KEY}"})
            + "\n",
            encoding="utf-8",
        )
        (self.root / "glm-workers.json").write_text(
            json.dumps({"c": "${CCR_MINIMAX_API_KEY}"}) + "\n", encoding="utf-8"
        )
        (self.root / "ocr-reviewers.json").write_text(
            json.dumps({"d": "${CCR_OPENROUTER_API_KEY}"}) + "\n", encoding="utf-8"
        )
        (self.root / "fallback-policy.json").write_text(
            json.dumps(
                {
                    "consumers": {
                        "config.json": {},
                        "config-auth.json": {},
                        "glm-workers.json": {},
                        "ocr-reviewers.json": {},
                    },
                    "providers": [{"name": "zai", "api_key": "${CCR_ZAI_API_KEY}"}],
                }
            )
            + "\n",
            encoding="utf-8",
        )

    def test_slots_lists_each_unique_reference_once(self):
        self.write_consumers()
        self.write_credentials({SLOT: SAMPLE})
        code, stdout, stderr = self.run_cli("slots")
        self.assertEqual(code, 0, stderr)
        lines = stdout.splitlines()
        self.assertEqual(len(lines), 3)
        names = [line.split("slot=", 1)[1].split(" ", 1)[0] for line in lines]
        self.assertEqual(
            names, ["CCR_MINIMAX_API_KEY", "CCR_OPENROUTER_API_KEY", "CCR_ZAI_API_KEY"]
        )
        zai = next(line for line in lines if SLOT in line)
        self.assertIn("present=true", zai)
        self.assertIn("source=credentials", zai)
        self.assertIn(f"sha256={digest(SAMPLE)}", zai)
        self.assertIn(f"length={len(SAMPLE)}", zai)
        self.assertNotIn(SAMPLE, stdout)

    def test_slots_reports_a_reference_that_is_not_stored(self):
        self.write_consumers()
        self.write_credentials({SLOT: SAMPLE})
        code, stdout, stderr = self.run_cli("slots")
        self.assertEqual(code, 0, stderr)
        minimax = next(
            line for line in stdout.splitlines() if "CCR_MINIMAX_API_KEY" in line
        )
        self.assertIn("present=false", minimax)
        self.assertIn("sha256=-", minimax)

    def test_slots_reports_a_reference_resolved_from_the_environment(self):
        self.write_consumers()
        self.write_credentials({SLOT: SAMPLE})
        with mock.patch.dict(os.environ, {"CCR_MINIMAX_API_KEY": "from-environment"}):
            code, stdout, stderr = self.run_cli("slots")
        self.assertEqual(code, 0, stderr)
        minimax = next(
            line for line in stdout.splitlines() if "CCR_MINIMAX_API_KEY" in line
        )
        self.assertIn("present=true", minimax)
        self.assertIn("source=environment", minimax)
        self.assertIn(f"sha256={digest('from-environment')}", minimax)


class VerifyCommandTests(KeyCliTestCase):
    """`verify` runs the shared policy preflight and returns its exit code."""

    def fake_policy(self, body: str, exit_code: int) -> None:
        """Install a fake ccr-fallback-policy on PATH."""
        script = self.bin_dir / "ccr-fallback-policy"
        script.write_text(
            "#!/usr/bin/env python3\nimport sys\n"
            + body
            + f"\nsys.exit({exit_code})\n",
            encoding="utf-8",
        )
        script.chmod(0o755)

    def with_policy_path(self) -> mock._patch_dict:
        """Prepend the fake policy directory to PATH."""
        return mock.patch.dict(
            os.environ, {"PATH": f"{self.bin_dir}{os.pathsep}{os.environ['PATH']}"}
        )

    def test_verify_returns_the_preflight_exit_code(self):
        self.fake_policy("print('{\"ok\": false}')", 1)
        with self.with_policy_path():
            code, stdout, _stderr = self.run_cli("verify")
        self.assertEqual(code, 1)
        self.assertIn("ok", stdout)

    def test_verify_returns_zero_when_the_preflight_succeeds(self):
        self.fake_policy("print('{\"ok\": true}')", 0)
        with self.with_policy_path():
            code, stdout, _stderr = self.run_cli("verify")
        self.assertEqual(code, 0)
        self.assertIn("ok", stdout)

    def test_verify_redacts_a_credential_value_from_the_child_output(self):
        self.write_credentials({SLOT: SAMPLE})
        self.fake_policy(f'print(\'{{"detail": "{SAMPLE}"}}\')', 0)
        with self.with_policy_path():
            code, stdout, stderr = self.run_cli("verify")
        self.assertEqual(code, 0)
        self.assertNotIn(SAMPLE, stdout)
        self.assertNotIn(SAMPLE, stderr)
        self.assertIn("<redacted>", stdout)

    def test_verify_reports_a_missing_policy_command(self):
        with mock.patch.dict(os.environ, {"PATH": str(self.bin_dir)}):
            code, _stdout, stderr = self.run_cli("verify")
        self.assertEqual(code, 127)
        self.assertIn("ccr-fallback-policy", stderr)


if __name__ == "__main__":
    unittest.main()
