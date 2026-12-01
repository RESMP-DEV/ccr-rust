#!/usr/bin/env python3
"""Turn macOS Python crash reports into documentation and a triage launch.

macOS writes a ``.ips`` report when a Python process aborts. This tool watches
those reports, groups them by signature, renders one Markdown document per
signature with the frames, environment, and launching coalition, and can hand
the document to a bounded ``ccr-worker`` triage run. It never sends anything to
Apple and never swallows an exception in the crashing process.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from collections import defaultdict
from datetime import datetime, timezone
from pathlib import Path

HOME = Path.home()
REPORTS = HOME / "Library/Logs/DiagnosticReports"
STATE = HOME / ".local/state/ccr-crash-watch"
DOCS = STATE / "docs"
SEEN = STATE / "seen.json"
AUDIT = STATE / "audit.jsonl"
KILL_SWITCH = STATE / "DISABLED"
FRAME_BLACKLIST = ("abort", "__pthread_kill", "pthread_kill", "__abort_message",
                   "demangling_terminate_handler", "_objc_terminate", "std::__terminate",
                   "__cxxabiv1::failed_throw", "__cxa_throw", "objc_exception_throw")


def load_ips(path: Path) -> dict | None:
    try:
        lines = path.read_text(errors="replace").splitlines()
        header = json.loads(lines[0])
        body = json.loads("\n".join(lines[1:]))
    except (OSError, ValueError, IndexError):
        return None
    exception = body.get("exception") or {}
    faulting = body.get("faultingThread")
    frames: list[str] = []
    threads = body.get("threads") or []
    if faulting is not None and faulting < len(threads):
        for frame in threads[faulting].get("frames", []):
            symbol = frame.get("symbol")
            if symbol:
                frames.append(symbol)
    images = [img.get("path") or "" for img in body.get("usedImages", [])]
    mlx_image = next((p for p in images if "libmlx" in p), "")
    python_image = next((p for p in images if "Python.framework" in p), "")
    mlx_frame = next((f for f in frames if "mlx" in f.lower()), "")
    meaningful = mlx_frame or next(
        (f for f in frames
         if f not in FRAME_BLACKLIST and not f.startswith(("std::", "__", "_objc_"))),
        frames[0] if frames else "unknown")
    return {
        "file": path.name,
        "captured_at": header.get("timestamp") or body.get("captureTime"),
        "proc_name": body.get("procName") or header.get("app_name"),
        "proc_path": body.get("procPath"),
        "coalition": body.get("coalitionName"),
        "parent": body.get("parentProc"),
        "exception_type": exception.get("type"),
        "signal": exception.get("signal"),
        "termination": (body.get("termination") or {}).get("indicator"),
        "frames": frames[:20],
        "top_frame": meaningful,
        "mlx_image": mlx_image,
        "python_image": python_image,
    }


def signature(record: dict) -> str:
    parts = [record.get("proc_name") or "?", record.get("exception_type") or "?",
             record.get("signal") or "?", record.get("top_frame") or "?",
             record.get("coalition") or "?"]
    slug = re.sub(r"[^A-Za-z0-9_.:-]+", "-", "|".join(parts)).strip("-")
    return slug[:180]


def render_markdown(records: list[dict]) -> str:
    first = min(r["captured_at"] for r in records)
    last = max(r["captured_at"] for r in records)
    head = records[0]
    lines = [
        f"# Python crash: {head['top_frame']}",
        "",
        f"- Signature: `{signature(head)}`",
        f"- Count: {len(records)}",
        f"- First seen: {first}",
        f"- Last seen: {last}",
        f"- Process: `{head.get('proc_name')}` at `{head.get('proc_path')}`",
        f"- Exception: {head.get('exception_type')} / {head.get('signal')} / {head.get('termination')}",
        f"- Launching coalition: `{head.get('coalition')}`",
        f"- Parent: `{head.get('parent')}`",
        f"- MLX image: `{head.get('mlx_image') or 'none'}`",
        f"- Python image: `{head.get('python_image') or 'none'}`",
        "",
        "## Faulting thread",
        "",
    ]
    for frame in head.get("frames", []):
        lines.append(f"- `{frame}`")
    lines += [
        "",
        "## What this document is for",
        "",
        "This is the automatic replacement for pressing send feedback on a crash",
        "dialog. It records the signature, the frames, the environment, and the",
        "launching context so a triage worker can propose or apply a fix.",
        "",
        "## Fix candidate",
        "",
        "A crash at Metal device creation under a background or sandboxed",
        "coalition means the process could not enumerate a Metal device and the",
        "library indexed device zero without a guard. The fix belongs in the",
        "caller: detect an empty device list and fall back, or stop invoking the",
        "GPU library from that context.",
        "",
    ]
    return "\n".join(lines)


def load_seen() -> set[str]:
    try:
        return set(json.loads(SEEN.read_text()))
    except (OSError, ValueError):
        return set()


def save_seen(seen: set[str]) -> None:
    STATE.mkdir(parents=True, exist_ok=True)
    SEEN.write_text(json.dumps(sorted(seen)))


def audit(event: str, **fields) -> None:
    STATE.mkdir(parents=True, exist_ok=True)
    with AUDIT.open("a", encoding="utf-8") as stream:
        stream.write(json.dumps({"ts": datetime.now(timezone.utc).isoformat(),
                                 "event": event, **fields}) + "\n")


def scan(reports_dir: Path = REPORTS) -> dict:
    seen = load_seen()
    groups: dict[str, list[dict]] = defaultdict(list)
    fresh = 0
    for path in sorted(reports_dir.glob("Python-*.ips")):
        if path.name in seen:
            continue
        record = load_ips(path)
        if record is None:
            continue
        groups[signature(record)].append(record)
        seen.add(path.name)
        fresh += 1
    DOCS.mkdir(parents=True, exist_ok=True)
    docs = {}
    for sig, records in groups.items():
        document = DOCS / f"{sig}.md"
        document.write_text(render_markdown(records))
        docs[sig] = {"count": len(records), "doc": str(document),
                     "top_frame": records[0]["top_frame"],
                     "coalition": records[0]["coalition"]}
        audit("crash_signature", signature=sig, count=len(records), doc=str(document))
    save_seen(seen)
    return {"fresh_reports": fresh, "signatures": docs,
            "reports_dir": str(reports_dir)}


def launch_triage(doc: Path, yes: bool) -> dict:
    if not yes:
        raise SystemExit("refusing to launch a worker without --yes")
    brief = doc.read_text(encoding="utf-8")
    output = STATE / f"triage-{datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%SZ')}.txt"
    command = [
        "ccr-worker", "--cwd", str(HOME), "--read-only", "--no-qoder-primary",
        "--timeout-profile", "quick", "--output", str(output), brief,
    ]
    result = subprocess.run(command, capture_output=True, text=True, timeout=120, check=False)
    audit("launch_triage", doc=str(doc), output=str(output), exit_code=result.returncode)
    return {"exit_code": result.returncode, "output": str(output),
            "stderr": result.stderr.strip()[-400:]}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog="""example:
  ccr-crash-watch scan
  ccr-crash-watch launch --doc ~/.local/state/ccr-crash-watch/docs/<signature>.md --yes

anti-pattern: reading .ips files by hand or pressing send feedback on a crash
dialog. Let the watcher produce the document and the triage path.""")
    sub = parser.add_subparsers(dest="verb", required=True)
    sub.add_parser("scan", help="parse new Python crash reports into documents")
    launch = sub.add_parser("launch", help="hand one document to a triage worker")
    launch.add_argument("--doc", required=True, type=Path)
    launch.add_argument("--yes", action="store_true")
    args = parser.parse_args(argv)
    if KILL_SWITCH.exists():
        print(json.dumps({"disabled": True, "kill_switch": str(KILL_SWITCH)}))
        return 0
    if args.verb == "scan":
        print(json.dumps(scan(), indent=2))
        return 0
    if args.verb == "launch":
        print(json.dumps(launch_triage(args.doc, args.yes)))
        return 0
    return 2


if __name__ == "__main__":
    sys.exit(main())
