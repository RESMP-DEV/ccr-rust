#!/usr/bin/env python3
"""Store, rotate, and inspect CCR runtime credential slots without echoing secrets.

CCR listeners read one flat JSON object of credential slots from
``~/.claude-code-router/runtime-credentials.json`` (mode 0600), where names
such as ``CCR_ZAI_API_KEY`` map to secret strings. This CLI is the operator
surface for that file: the value is read with ``getpass`` so it is never
echoed, never appears in argv, in the environment, or in a log, and the file is
replaced atomically so a listener never reads a half-written credential map.

Subcommands:
  set SLOT      store a secret in SLOT, creating or replacing the value
  rotate SLOT   replace an existing SLOT value; backs the prior file up first
  show SLOT     print the slot digest prefix, length, file mode, and path
  slots         list the credential references the consumer configs require
  verify        run ``ccr-fallback-policy preflight --json`` and return its code

Environment overrides, used by the tests and by operators who keep the
credential file elsewhere:
  CCR_CREDENTIAL_FILE   path of the credential JSON file
  CCR_POLICY_ROOT       directory holding the consumer configs and the policy

Only the Python standard library is used.
"""

from __future__ import annotations

import argparse
import getpass
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Iterable, Mapping, Sequence
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

CREDENTIAL_FILE_NAME = "runtime-credentials.json"
POLICY_FILE_NAME = "fallback-policy.json"
LEDGER_FILE_NAME = "credential-rotations.jsonl"
# The four registered consumer configurations. The shared policy file names the
# same four; both sources are scanned so a consumer added to the policy is
# reported even when this constant is not yet updated.
CONSUMER_CONFIG_NAMES = (
    "config.json",
    "config-auth.json",
    "workers.json",
    "reviewers.json",
)
SLOT_PATTERN = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
ENV_REF = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}")
DIGEST_PREFIX_LENGTH = 12
FILE_MODE = 0o600
DIRECTORY_MODE = 0o700
REDACTED = "<redacted>"
BACKUP_LABEL = "key-rotation"
POLICY_COMMAND = "ccr-fallback-policy"
PROBE_TIMEOUT_SECONDS = 15.0
CHILD_TIMEOUT_SECONDS = 900.0

EXIT_OK = 0
EXIT_USAGE = 1
EXIT_ERROR = 2
EXIT_TIMEOUT = 124
EXIT_MISSING_COMMAND = 127
EXIT_ABORTED = 130


def policy_root() -> Path:
    """Directory holding the consumer configs, the policy file, and the credentials."""
    override = os.environ.get("CCR_POLICY_ROOT", "").strip()
    if override:
        return Path(override).expanduser()
    return Path.home() / ".claude-code-router"


def credential_path() -> Path:
    """Path of the credential JSON file this tool reads and writes."""
    override = os.environ.get("CCR_CREDENTIAL_FILE", "").strip()
    if override:
        return Path(override).expanduser()
    return policy_root() / CREDENTIAL_FILE_NAME


def ledger_path() -> Path:
    """Rotation ledger, beside the credential file whose rotations it records."""
    return credential_path().parent / LEDGER_FILE_NAME


def resolve_target(path: Path) -> Path:
    """Resolve a symlinked file so the link survives an atomic replace."""
    return Path(os.path.realpath(path))


def fsync_directory(directory: Path) -> None:
    """Make a rename durable; a filesystem that refuses the sync is not fatal."""
    try:
        descriptor = os.open(directory, os.O_RDONLY)
    except OSError:
        return
    try:
        os.fsync(descriptor)
    except OSError:
        pass
    finally:
        os.close(descriptor)


def load_credentials(path: Path) -> dict[str, str]:
    """Load the credential map, keeping only string slots."""
    if not path.exists():
        return {}
    with open(path, encoding="utf-8") as handle:
        document = json.load(handle)
    if not isinstance(document, dict):
        raise TypeError(f"Expected a JSON object of credential slots: {path}")
    slots: dict[str, str] = {}
    for name, value in document.items():
        if not isinstance(name, str) or not isinstance(value, str):
            raise TypeError(f"Credential slot values must be strings: {path}")
        slots[name] = value
    return slots


def digest_prefix(value: str) -> str:
    """Identify a value by its sha256 prefix without revealing it."""
    return hashlib.sha256(value.encode("utf-8")).hexdigest()[:DIGEST_PREFIX_LENGTH]


def atomic_write(path: Path, document: Mapping[str, Any]) -> None:
    """Replace one file with one complete document; never a partial write."""
    target = resolve_target(path)
    if not target.parent.exists():
        target.parent.mkdir(parents=True, mode=DIRECTORY_MODE)
    descriptor, staged = tempfile.mkstemp(prefix=f".{target.name}.", dir=target.parent)
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
            os.fchmod(handle.fileno(), FILE_MODE)
            json.dump(dict(document), handle, indent=2)
            handle.write("\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(staged, target)
        os.chmod(target, FILE_MODE)
        fsync_directory(target.parent)
    finally:
        Path(staged).unlink(missing_ok=True)


def backup_path(target: Path, slot: str, stamp: str) -> Path:
    """Path of the pre-rotation backup of the credential file."""
    return target.parent / f"{target.name}.bak-{stamp}-pre-{slot}-{BACKUP_LABEL}"


def free_backup_path(target: Path, slot: str, stamp: str) -> Path:
    """First free backup path for one rotation.

    The stamp has one-second granularity, so two rotations of the same slot
    inside one second would collide; the loser takes the next free suffix
    instead of failing the rotation.
    """
    candidate = backup_path(target, slot, stamp)
    suffix = 0
    while candidate.exists():
        suffix += 1
        candidate = backup_path(target, slot, f"{stamp}-{suffix}")
    return candidate


def write_backup(source: Path, destination: Path) -> None:
    """Copy the current credential file aside before it is replaced."""
    payload = source.read_bytes()
    descriptor = os.open(destination, os.O_WRONLY | os.O_CREAT | os.O_EXCL, FILE_MODE)
    try:
        with os.fdopen(descriptor, "wb") as handle:
            handle.write(payload)
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(destination, FILE_MODE)
    except BaseException:
        destination.unlink(missing_ok=True)
        raise


def append_ledger(path: Path, entry: Mapping[str, Any]) -> None:
    """Append one rotation record; the ledger is private like the credentials."""
    line = json.dumps(dict(entry), sort_keys=True) + "\n"
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, FILE_MODE)
    with os.fdopen(descriptor, "a", encoding="utf-8") as handle:
        os.fchmod(handle.fileno(), FILE_MODE)
        handle.write(line)
        handle.flush()
        os.fsync(handle.fileno())


def validate_slot(slot: str) -> str:
    """Reject a slot name that is not an environment reference name."""
    if not SLOT_PATTERN.fullmatch(slot):
        raise ValueError(f"Invalid credential slot name: {slot!r}")
    return slot


def read_secret(prompt: str) -> str:
    """Read one secret line from the terminal without echoing it."""
    return getpass.getpass(prompt)


def prompt_for_value(slot: str) -> str:
    """Read and validate one credential value."""
    value = read_secret(f"Value for {slot}: ").strip()
    if not value:
        raise ValueError(f"Refusing to store an empty value for {slot}")
    return value


def redact(text: str, values: Iterable[str]) -> str:
    """Remove every known credential value from text that will be printed."""
    for value in values:
        if value:
            text = text.replace(value, REDACTED)
    return text


def stored_values(path: Path) -> list[str]:
    """Credential values held by the file, for redacting foreign output."""
    try:
        return list(load_credentials(path).values())
    except (OSError, TypeError, ValueError):
        return []


def timestamp() -> str:
    """UTC timestamp used in backup names and ledger records."""
    return datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")


def iso_timestamp() -> str:
    """UTC timestamp in ISO 8601 form for the rotation ledger."""
    return datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")


def report(slot: str, value: str, target: Path) -> None:
    """Print the one line that identifies a slot without revealing it."""
    mode = target.stat().st_mode & 0o777 if target.exists() else 0
    print(
        f"slot={slot} sha256={digest_prefix(value)} length={len(value)}"
        f" mode={mode:04o} path={target}"
    )


def command_set(args: argparse.Namespace) -> int:
    """Store a secret in a slot, creating or replacing the credential file."""
    slot = validate_slot(args.slot)
    path = credential_path()
    slots = load_credentials(path)
    value = prompt_for_value(slot)
    slots[slot] = value
    atomic_write(path, slots)
    report(slot, value, resolve_target(path))
    return EXIT_OK


def command_rotate(args: argparse.Namespace) -> int:
    """Replace an existing slot value after backing the prior file up."""
    slot = validate_slot(args.slot)
    path = credential_path()
    slots = load_credentials(path)
    if slot not in slots:
        raise ValueError(f"No existing value for {slot}; use set to create it")
    previous = slots[slot]
    value = prompt_for_value(slot)
    target = resolve_target(path)
    backup = free_backup_path(target, slot, timestamp())
    write_backup(target, backup)
    slots[slot] = value
    atomic_write(path, slots)
    append_ledger(
        ledger_path(),
        {
            "timestamp": iso_timestamp(),
            "slot": slot,
            "old_sha256_prefix": digest_prefix(previous),
            "old_length": len(previous),
            "new_sha256_prefix": digest_prefix(value),
            "new_length": len(value),
            "credential_file": str(target),
            "backup": str(backup),
        },
    )
    report(slot, value, target)
    print(f"backup={backup}")
    print(f"ledger={ledger_path()}")
    return EXIT_OK


def command_show(args: argparse.Namespace) -> int:
    """Print the digest, length, mode, and path of one stored slot."""
    slot = validate_slot(args.slot)
    path = credential_path()
    slots = load_credentials(path)
    if slot not in slots:
        raise ValueError(f"No value stored for {slot}")
    report(slot, slots[slot], resolve_target(path))
    return EXIT_OK


def scanned_files(root: Path) -> list[Path]:
    """The four consumer configs plus the shared policy file."""
    names = set(CONSUMER_CONFIG_NAMES)
    policy = root / POLICY_FILE_NAME
    if policy.is_file():
        try:
            document = json.loads(policy.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            document = None
        if isinstance(document, dict) and isinstance(document.get("consumers"), dict):
            names.update(str(name) for name in document["consumers"])
    files = [root / name for name in sorted(names)]
    files.append(policy)
    return files


def collect_references(root: Path) -> list[str]:
    """Unique credential references named by the consumer configs and policy."""
    names: set[str] = set()
    for path in scanned_files(root):
        try:
            text = path.read_text(encoding="utf-8")
        except OSError:
            continue
        names.update(ENV_REF.findall(text))
    return sorted(names)


def command_slots(args: argparse.Namespace) -> int:
    """List every credential reference the consumer configs require."""
    root = policy_root()
    path = credential_path()
    stored = load_credentials(path)
    for name in collect_references(root):
        value = stored.get(name)
        source = "credentials"
        if value is None:
            value = os.environ.get(name)
            source = "environment" if value else "none"
        if value is None:
            print(f"slot={name} present=false source={source} sha256=- length=0")
        else:
            print(
                f"slot={name} present=true source={source}"
                f" sha256={digest_prefix(value)} length={len(value)}"
            )
    return EXIT_OK


def command_verify(args: argparse.Namespace) -> int:
    """Run the shared policy preflight and return its exit code."""
    command = shutil.which(POLICY_COMMAND)
    if command is None:
        print(f"ccr-key: {POLICY_COMMAND} is not on PATH", file=sys.stderr)
        return EXIT_MISSING_COMMAND
    argv = [
        command,
        "preflight",
        "--root",
        str(policy_root()),
        "--timeout",
        str(args.timeout),
        "--json",
    ]
    try:
        # argv is built locally from the resolved policy binary and operator
        # flags; no shell or untrusted string reaches the executable.
        completed = subprocess.run(  # noqa: S603 - argv built locally, no shell
            argv,
            capture_output=True,
            text=True,
            timeout=CHILD_TIMEOUT_SECONDS,
            check=False,
        )
    except subprocess.TimeoutExpired:
        print(f"ccr-key: {POLICY_COMMAND} preflight timed out", file=sys.stderr)
        return EXIT_TIMEOUT
    values = stored_values(credential_path())
    output = redact(completed.stdout, values).rstrip("\n")
    error = redact(completed.stderr, values).rstrip("\n")
    if output:
        print(output)
    if error:
        print(error, file=sys.stderr)
    return completed.returncode


def build_parser() -> argparse.ArgumentParser:
    """Build the ccr-key command line."""
    parser = argparse.ArgumentParser(
        prog="ccr-key",
        description="Store, rotate, and inspect CCR runtime credential slots.",
        epilog=(
            "examples:\n"
            "  ccr-key set CCR_ZAI_API_KEY\n"
            "  ccr-key rotate CCR_ZAI_API_KEY\n"
            "  ccr-key show CCR_ZAI_API_KEY\n"
            "  ccr-key slots\n"
            "  ccr-key verify"
        ),
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    commands = parser.add_subparsers(dest="command", required=True)

    set_command = commands.add_parser(
        "set", help="Store a secret in a credential slot."
    )
    set_command.add_argument("slot", help="Slot name, for example CCR_ZAI_API_KEY.")
    set_command.set_defaults(handler=command_set)

    rotate_command = commands.add_parser(
        "rotate", help="Replace an existing slot value and back the file up."
    )
    rotate_command.add_argument("slot", help="Slot name, for example CCR_ZAI_API_KEY.")
    rotate_command.set_defaults(handler=command_rotate)

    show_command = commands.add_parser(
        "show", help="Print the digest, length, mode, and path of one slot."
    )
    show_command.add_argument("slot", help="Slot name, for example CCR_ZAI_API_KEY.")
    show_command.set_defaults(handler=command_show)

    slots_command = commands.add_parser(
        "slots", help="List the credential references the consumer configs require."
    )
    slots_command.set_defaults(handler=command_slots)

    verify_command = commands.add_parser(
        "verify", help="Run the shared policy preflight and return its exit code."
    )
    verify_command.add_argument(
        "--timeout",
        type=float,
        default=PROBE_TIMEOUT_SECONDS,
        help="Per-provider credential probe timeout in seconds (default: 15)",
    )
    verify_command.set_defaults(handler=command_verify)
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    """Run one ccr-key subcommand and return its exit code."""
    parser = build_parser()
    args = parser.parse_args(argv)
    handler = getattr(args, "handler", None)
    if handler is None:
        parser.print_help()
        return EXIT_USAGE
    try:
        return int(handler(args))
    except KeyboardInterrupt:
        print("ccr-key: aborted", file=sys.stderr)
        return EXIT_ABORTED
    except EOFError:
        print("ccr-key: no value was entered", file=sys.stderr)
        return EXIT_USAGE
    except json.JSONDecodeError as exc:
        print(f"ccr-key: credential file is not valid JSON: {exc}", file=sys.stderr)
        return EXIT_ERROR
    except (ValueError, TypeError) as exc:
        print(f"ccr-key: {exc}", file=sys.stderr)
        return EXIT_USAGE
    except OSError as exc:
        print(f"ccr-key: {exc}", file=sys.stderr)
        return EXIT_ERROR


if __name__ == "__main__":
    sys.exit(main())
