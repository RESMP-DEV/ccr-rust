#!/usr/bin/env python3
"""Machine-local anomaly scan with deterministic fixes and worker triage.

The scan is read-only. Fixes and triage launches are opt-in through ``apply``
and ``launch`` with ``--yes``, and every action is appended to an audit log.
Predicates are pure functions over collected data so they can be unit tested
without network, services, or the live queue.
"""

from __future__ import annotations

import argparse
import errno
import json
import re
import sqlite3
import subprocess
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timedelta, timezone
from pathlib import Path
from urllib.parse import urlparse

HOME = Path.home()
STATE = HOME / ".local/state/ccr-anomaly"
AUDIT = STATE / "audit.jsonl"
KILL_SWITCH = STATE / "DISABLED"
QUEUE_DB = HOME / ".local/state/ocr-poller/webhook/queue.sqlite3"
OPENRABBIT_DB = HOME / ".local/state/openrabbit/openrabbit.sqlite3"
SERVED_TSV = (
    HOME / "ccr-rust/build/reports/glm54-utilization-20261124/ccr_served_counts.tsv"
)
WATCH_JSONL = HOME / "ccr-rust/build/reports/zai-quota-watch/watch.jsonl"
SERVED_LANES = {
    "service.stdout.log": "main",
    "glm-workers.stdout.log": "worker",
    "ocr.stdout.log": "ocr",
}
LISTENERS = {
    "main": 3456,
    "worker": 3457,
    "ocr": 3458,
    "auth": 3461,
    "openrabbit": 8791,
}
HEALTH_PATHS = {
    3456: "/health",
    3457: "/health",
    3458: "/health",
    3461: "/health",
    8791: "/healthz",
    8787: "/healthz",
}
# Only the CCR lanes serve the token-audit ring. OpenRabbit is a GitHub App
# service on its own port and answers no such endpoint, so probing it here
# would add a guaranteed failure to every scan.
TOKEN_AUDIT_LISTENERS = {
    name: port
    for name, port in LISTENERS.items()
    if name in {"main", "worker", "ocr", "auth"}
}
GUARD_LEDGERS = {
    "zai-quota-watch": (
        HOME / "ccr-rust/build/reports/zai-quota-watch/watch.jsonl",
        120,
    ),
    "modelctl-guard-zcode": (HOME / ".local/share/modelctl/guard/zcode.jsonl", 60),
    "modelctl-guard-minimax": (HOME / ".local/share/modelctl/guard/minimax.jsonl", 60),
}
RUNNER_TIMEOUT_SECONDS = 3600
PENDING_RETRY_FLOOR = 3

# Capacity-unavailable checks. A registered provider whose endpoint refuses
# connections and a tier that has been rate-limited without a single answer
# are capacity facts, not healthy seats. Reporting them as silent successes
# is what let two dead tiers sit in the automatic chain for two days:
# local35 refused 1,099 consecutive attempts and zai-alt took 466 rate limits
# with no success. Both findings name the seat and its restore condition so
# an operator can tell a blocked tier from a broken one.
CAPACITY_PROBE_TIMEOUT_SECONDS = 3.0
CAPACITY_LOG_TAIL_BYTES = 4_000_000
CAPACITY_RATE_LIMIT_STREAK_FLOOR = 3
TRIAGE_TIMEOUT_SECONDS = {"quick": 930, "review": 1830, "deep": 3630}
LOOPBACK_HOSTS = ("127.0.0.1", "localhost", "::1")
LANE_STDERR_LOGS = {
    "main": HOME / ".claude-code-router/logs/service.stderr.log",
    "worker": HOME / ".claude-code-router/logs/glm-workers.stderr.log",
    "ocr": HOME / ".claude-code-router/logs/ocr.stderr.log",
    "auth": HOME / ".claude-code-router/logs/auth-service.stderr.log",
}
# The router writes colored stderr: the SGR codes sit inside the line, around
# field values such as "tier=" and the tier name, so the codes have to come
# out before any line is matched.
ANSI_SGR = re.compile(r"\x1b\[[0-9;]*m")
LOG_TIMESTAMP = re.compile(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d+Z)")
LOG_TRYING = re.compile(r"Trying (\S+) \(([^)]+)\), attempt")
LOG_SUCCESS = re.compile(r"Success on ([A-Za-z0-9_.-]+) after")
LOG_FAILURE = re.compile(r"Failed ([A-Za-z0-9_.-]+) attempt")
LOG_RATE_LIMIT = re.compile(r"Rate limited, backing off tier=([^,\s]+)")


def now_utc() -> int:
    return int(time.time())


def audit(event: str, **fields) -> None:
    STATE.mkdir(parents=True, exist_ok=True)
    record = {"ts": datetime.now(timezone.utc).isoformat(), "event": event, **fields}
    with AUDIT.open("a", encoding="utf-8") as stream:
        stream.write(json.dumps(record) + "\n")


def http_status(url: str, timeout: float = 3.0) -> int | None:
    try:
        with urllib.request.urlopen(url, timeout=timeout) as response:
            return response.status
    except (urllib.error.URLError, OSError, ValueError):
        return None


def collect_listeners() -> dict[str, dict]:
    out = {}
    for name, port in LISTENERS.items():
        status = http_status(f"http://127.0.0.1:{port}{HEALTH_PATHS[port]}")
        out[name] = {
            "port": port,
            "health_status": status,
            "healthy": status is not None and status < 500,
        }
    webhook = http_status(f"http://127.0.0.1:8787{HEALTH_PATHS[8787]}")
    out["ocr-webhook"] = {
        "port": 8787,
        "health_status": webhook,
        "healthy": webhook is not None and webhook < 500,
    }
    return out


def collect_quota() -> dict | None:
    try:
        result = subprocess.run(
            ["modelctl", "usage", "--provider", "zcode", "--json"],
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if result.returncode != 0:
        return None
    try:
        payload = json.loads(result.stdout)
    except ValueError:
        return None
    for entry in payload.get("entries", []):
        if entry.get("category") == "model_capacity":
            return {
                "remaining_percent": entry.get("remaining_percent"),
                "window_end": entry.get("window_end"),
                "window_end_iso": entry.get("window_end_iso"),
            }
    return None


def collect_queue(path: Path = QUEUE_DB) -> dict:
    if not path.exists():
        return {"exists": False, "running": [], "pending": [], "counts": {}}
    try:
        conn = sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=10)
    except sqlite3.Error as error:
        return {
            "exists": path.exists(),
            "running": [],
            "pending": [],
            "counts": {},
            "error": f"{type(error).__name__}: {error}",
        }
    try:
        conn.row_factory = sqlite3.Row
        cur = conn.cursor()
        counts = {
            row["status"]: row["n"]
            for row in cur.execute(
                "SELECT status, COUNT(*) AS n FROM jobs GROUP BY status"
            )
        }
        running = [
            dict(row)
            for row in cur.execute(
                "SELECT repo, pr, profile, status, generation, retry_at, claimed_at, claimed_slot "
                "FROM jobs WHERE status='running'"
            )
        ]
        pending = [
            dict(row)
            for row in cur.execute(
                "SELECT repo, pr, profile, status, generation, retry_at, claimed_at, claimed_slot "
                "FROM jobs WHERE status='pending' AND retry_at > 0"
            )
        ]
    except sqlite3.Error as error:
        # A retired queue database can keep its file after the jobs table is
        # gone. That is an absent queue, not a broken scan.
        return {
            "exists": True,
            "running": [],
            "pending": [],
            "counts": {},
            "error": f"{type(error).__name__}: {error}",
        }
    finally:
        conn.close()
    # Keep the JSON readable: the dormant rows number in the hundreds.
    return {
        "exists": True,
        "running": running,
        "pending": pending[:10],
        "pending_total": len(pending),
        "counts": counts,
    }


def collect_openrabbit_queue(path: Path = OPENRABBIT_DB) -> dict:
    """Inspect the OpenRabbit job queue in read-only mode.

    OpenRabbit keeps its job rows in the same shape the ocr-poller queue
    used, but with a different schema: the lane is a job kind rather than a
    profile, and the pending status is spelled ``queued``. The rows are
    normalized to the shared queue shape so one predicate set covers both
    queues, and a missing or retired database reports itself as absent
    instead of raising.
    """
    if not path.exists():
        return {"exists": False, "running": [], "pending": [], "counts": {}}
    try:
        conn = sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=10)
    except sqlite3.Error as error:
        return {
            "exists": path.exists(),
            "running": [],
            "pending": [],
            "counts": {},
            "error": f"{type(error).__name__}: {error}",
        }
    try:
        conn.row_factory = sqlite3.Row
        cur = conn.cursor()
        counts = {
            row["status"]: row["n"]
            for row in cur.execute(
                "SELECT status, COUNT(*) AS n FROM jobs GROUP BY status"
            )
        }
        running = [
            _normalize_openrabbit_row(row)
            for row in cur.execute(
                "SELECT repo, pr, kind, status, generation, attempts, retry_at, "
                "claimed_at FROM jobs WHERE status='running'"
            )
        ]
        pending = [
            _normalize_openrabbit_row(row)
            for row in cur.execute(
                "SELECT repo, pr, kind, status, generation, attempts, retry_at, "
                "claimed_at FROM jobs WHERE status='queued' AND retry_at > 0"
            )
        ]
    except sqlite3.Error as error:
        return {
            "exists": True,
            "running": [],
            "pending": [],
            "counts": {},
            "error": f"{type(error).__name__}: {error}",
        }
    finally:
        conn.close()
    return {
        "exists": True,
        "running": running,
        "pending": pending[:10],
        "pending_total": len(pending),
        "counts": counts,
    }


def _normalize_openrabbit_row(row: sqlite3.Row) -> dict:
    """Map an OpenRabbit job row onto the shared queue row shape."""
    record = dict(row)
    return {
        "repo": record.get("repo"),
        "pr": record.get("pr"),
        "profile": record.get("kind"),
        "status": record.get("status"),
        "generation": record.get("generation"),
        "attempts": record.get("attempts"),
        "retry_at": record.get("retry_at"),
        "claimed_at": record.get("claimed_at"),
    }


def collect_queues() -> dict[str, dict]:
    """Both job queues, keyed by lane name, each possibly absent."""
    return {
        "ocr-poller": collect_queue(QUEUE_DB),
        "openrabbit": collect_openrabbit_queue(OPENRABBIT_DB),
    }


def collect_guards(now: int | None = None) -> dict[str, dict]:
    now = now_utc() if now is None else now
    out = {}
    for name, (path, interval) in GUARD_LEDGERS.items():
        if not path.exists():
            out[name] = {
                "path": str(path),
                "interval": interval,
                "age_seconds": None,
                "fresh": False,
            }
            continue
        age = now - int(path.stat().st_mtime)
        out[name] = {
            "path": str(path),
            "interval": interval,
            "age_seconds": age,
            "fresh": age <= interval * 3,
        }
    return out


def collect_lane_rates() -> dict[str, int]:
    """Count requests in the last hour per listener from the token-audit ring."""
    cutoff = (datetime.now(timezone.utc) - timedelta(hours=1)).isoformat()
    rates = {}
    for name, port in TOKEN_AUDIT_LISTENERS.items():
        try:
            with urllib.request.urlopen(
                f"http://127.0.0.1:{port}/v1/token-audit", timeout=6
            ) as response:
                entries = json.loads(response.read())
        except (urllib.error.URLError, OSError, ValueError):
            continue
        if not isinstance(entries, list):
            continue
        count = sum(
            1
            for e in entries
            if isinstance(e, dict)
            and isinstance(e.get("timestamp"), str)
            and e["timestamp"] >= cutoff
        )
        rates[name] = count
    return rates


def read_log_tail(path: Path, tail_bytes: int = CAPACITY_LOG_TAIL_BYTES) -> str:
    """Read the last bytes of a log file, dropping the partial first line."""
    try:
        size = path.stat().st_size
        with path.open("rb") as stream:
            if size > tail_bytes:
                stream.seek(size - tail_bytes)
                stream.readline()
            return stream.read().decode("utf-8", errors="replace")
    except OSError:
        return ""


def collect_provider_outcomes(
    tail_bytes: int = CAPACITY_LOG_TAIL_BYTES,
) -> dict[str, dict]:
    """Per-provider attempt and outcome counts from the lane stderr logs.

    The router logs one "Trying" line per attempt and one outcome line per
    answer: a success, a rate limit, or a failure. A provider whose every
    recorded outcome since its last success is a rate limit has been
    continuously rate-limited, which is a capacity fact about the seat and
    not a healthy one. The scanned region is the bounded tail of each lane
    log, so a provider with no attempt in that region is idle rather than
    blocked and is not reported.
    """
    attempts: dict[str, int] = {}
    outcomes: dict[str, list[tuple[str, str]]] = {}
    for path in LANE_STDERR_LOGS.values():
        for raw in read_log_tail(path, tail_bytes).splitlines():
            line = ANSI_SGR.sub("", raw)
            stamp = LOG_TIMESTAMP.match(line)
            if not stamp:
                continue
            match = LOG_TRYING.search(line)
            if match:
                provider = match.group(2)
                attempts[provider] = attempts.get(provider, 0) + 1
                continue
            for pattern, kind in (
                (LOG_SUCCESS, "success"),
                (LOG_RATE_LIMIT, "rate_limit"),
                (LOG_FAILURE, "failure"),
            ):
                match = pattern.search(line)
                if match:
                    outcomes.setdefault(match.group(1), []).append(
                        (stamp.group(1), kind)
                    )
                    break
    summary: dict[str, dict] = {}
    for provider in set(attempts) | set(outcomes):
        records = sorted(outcomes.get(provider, []))
        kinds = [kind for _, kind in records]
        last_success_index = None
        for index, (_, kind) in enumerate(records):
            if kind == "success":
                last_success_index = index
        last_success = (
            records[last_success_index][0] if last_success_index is not None else None
        )
        after = (
            kinds[last_success_index + 1 :] if last_success_index is not None else kinds
        )
        summary[provider] = {
            "attempts": attempts.get(provider, 0),
            "successes": kinds.count("success"),
            "rate_limits": kinds.count("rate_limit"),
            "failures": kinds.count("failure"),
            "last_success": last_success,
            "outcomes_after_last_success": len(after),
            "all_rate_limited": bool(after)
            and all(kind == "rate_limit" for kind in after),
        }
    return summary


def probe_endpoint(url: str, timeout: float = CAPACITY_PROBE_TIMEOUT_SECONDS) -> dict:
    """Probe an endpoint and report whether the connection was refused."""
    try:
        with urllib.request.urlopen(url, timeout=timeout) as response:
            return {
                "reachable": True,
                "refused": False,
                "status": response.status,
                "error": None,
            }
    except urllib.error.HTTPError as error:
        # The endpoint answered, so the seat is up even though it rejected us.
        return {
            "reachable": True,
            "refused": False,
            "status": error.code,
            "error": None,
        }
    except urllib.error.URLError as error:
        reason = error.reason
        # ECONNREFUSED is 61 on macOS and 111 on Linux, so the portable test
        # is the exception class and the errno constant, not a literal code.
        refused = (
            isinstance(reason, ConnectionRefusedError)
            or getattr(reason, "errno", None) == errno.ECONNREFUSED
            or "refused" in str(reason).lower()
        )
        return {
            "reachable": False,
            "refused": refused,
            "status": None,
            "error": f"{type(reason).__name__}: {reason}",
        }
    except (OSError, ValueError) as error:
        return {
            "reachable": False,
            "refused": False,
            "status": None,
            "error": f"{type(error).__name__}: {error}",
        }


def load_fallback_policy():
    """Load the shared policy module that owns routes and provider state."""
    try:
        script_root = Path(__file__).resolve().parent
        if str(script_root) not in sys.path:
            sys.path.insert(0, str(script_root))
        return __import__("ccr_fallback_policy")
    except ImportError:
        return None


def collect_capacity_seats() -> list[dict]:
    """Providers the policy quarantined for unavailable capacity.

    The shared policy module owns both the provider set and the route chain,
    so the monitor reads them from there instead of keeping a second copy
    that could drift from the source policy. The quarantine list is the
    declaration of "this seat is out because it cannot serve", so it is the
    right set to check; a provider that merely left the chain for another
    reason (a parked Strata lane, an unauthorized Tetra host) is not a
    capacity failure and must not be reported as one.

    Only loopback endpoints are probed: a refused connection to a local
    service means that seat is dead, while a refused connection to a cloud
    provider is ordinary network noise and would make the finding flap. A
    cloud seat is judged from the router's own attempt log instead.
    """
    policy = load_fallback_policy()
    if policy is None:
        return []
    restore_conditions = getattr(policy, "MACHINE_REGISTERED_NOT_ROUTED", {})
    seats = []
    for name, condition in restore_conditions.items():
        provider = policy.MACHINE_SHARED_PROVIDERS.get(name)
        if not provider:
            continue
        url = provider.get("api_base_url") or ""
        if not url:
            continue
        seats.append(
            {
                "name": name,
                "api_base_url": url,
                "restore_condition": condition,
                "local": urlparse(url).hostname in LOOPBACK_HOSTS,
            }
        )
    return seats


def collect_active_routed_providers() -> set[str]:
    """Provider names referenced by any active machine consumer route."""
    policy = load_fallback_policy()
    if policy is None:
        return set()
    routes: list[str] = list(getattr(policy, "MACHINE_ROUTE_CHAIN", ()))
    routes.extend(getattr(policy, "MACHINE_CONSUMERS", {}).values())
    for extra in getattr(policy, "MACHINE_CONSUMER_ADDITIONAL_ROUTES", {}).values():
        routes.extend(extra)
    return {
        entry.split(",", 1)[0] for entry in routes if isinstance(entry, str) and entry
    }


def load_served_baseline(
    path: Path = SERVED_TSV, days: int = 28
) -> dict[str, dict[int, int]]:
    """Recorded per-hour zai served counts, keyed by lane then hour of day."""
    if not path.exists():
        return {}
    cutoff = datetime.now(timezone.utc) - timedelta(days=days)
    out: dict[str, dict[int, list[int]]] = {}
    with path.open(errors="replace") as stream:
        for line in stream:
            parts = line.rstrip("\n").split("\t")
            if len(parts) < 3 or parts[1].strip() != "zai":
                continue
            lane = SERVED_LANES.get(parts[2])
            if not lane:
                continue
            try:
                stamp = datetime.fromisoformat(parts[0]).replace(tzinfo=timezone.utc)
            except ValueError:
                continue
            if stamp < cutoff:
                continue
            out.setdefault(lane, {}).setdefault(stamp.hour, []).append(1)
    return {
        lane: {hour: len(rows) for hour, rows in hours.items()}
        for lane, hours in out.items()
    }


def evaluate_lane_ood(
    rates: dict[str, int], baseline: dict[str, dict[int, int]], hour: int
) -> list[dict]:
    """Flag a lane whose current hour exceeds its recorded maximum for that hour."""
    findings = []
    for lane, count in rates.items():
        recorded = baseline.get(lane, {}).get(hour)
        if not recorded:
            continue
        if count > recorded:
            findings.append(
                {
                    "id": "lane_rate_out_of_distribution",
                    "severity": "high",
                    "lane": lane,
                    "detail": f"{count} requests this hour against a recorded maximum of {recorded}",
                    "fix": "launch-triage",
                }
            )
    return findings


def load_quota_baseline(
    path: Path = WATCH_JSONL, days: int = 28
) -> dict[int, list[float]]:
    """Recorded hourly percentage increases of the 5-hour window, by hour of day."""
    if not path.exists():
        return {}
    cutoff = datetime.now(timezone.utc) - timedelta(days=days)
    samples: list[tuple[datetime, float]] = []
    with path.open(errors="replace") as stream:
        for line in stream:
            try:
                record = json.loads(line)
                stamp = datetime.fromisoformat(record["captured_at"])
                percentage = next(
                    (
                        float(limit["percentage"])
                        for limit in record["quota"]["limits"]
                        if limit.get("key") == "TOKENS_LIMIT|3"
                    ),
                    None,
                )
            except (ValueError, KeyError, TypeError):
                continue
            if percentage is None or stamp < cutoff:
                continue
            samples.append((stamp, percentage))
    samples.sort()
    hourly: dict[tuple[str, int], list[float]] = {}
    previous = None
    for stamp, percentage in samples:
        if previous is not None and percentage > previous:
            key = (stamp.strftime("%Y-%m-%d"), stamp.hour)
            hourly.setdefault(key, []).append(percentage - previous)
        previous = percentage
    out: dict[int, list[float]] = {}
    for (_, hour), deltas in hourly.items():
        out.setdefault(hour, []).append(sum(deltas))
    return out


def evaluate_quota_ood(
    current_hour_delta: float | None, baseline: dict[int, list[float]], hour: int
) -> list[dict]:
    """Flag an hourly window burn above the recorded maximum for that hour."""
    if current_hour_delta is None:
        return []
    recorded = baseline.get(hour) or []
    if not recorded:
        return []
    maximum = max(recorded)
    if current_hour_delta > maximum:
        return [
            {
                "id": "quota_burn_out_of_distribution",
                "severity": "high",
                "detail": f"{current_hour_delta:.1f} points burned this hour against a recorded maximum of {maximum:.1f}",
                "fix": "launch-triage",
            }
        ]
    return []


def current_hour_quota_delta(path: Path = WATCH_JSONL) -> float | None:
    """Percentage points consumed in the current clock hour, from the watcher."""
    if not path.exists():
        return None
    now = datetime.now(timezone.utc)
    start = now.replace(minute=0, second=0, microsecond=0)
    samples: list[tuple[datetime, float]] = []
    with path.open(errors="replace") as stream:
        for line in stream:
            try:
                record = json.loads(line)
                stamp = datetime.fromisoformat(record["captured_at"])
                percentage = next(
                    (
                        float(limit["percentage"])
                        for limit in record["quota"]["limits"]
                        if limit.get("key") == "TOKENS_LIMIT|3"
                    ),
                    None,
                )
            except (ValueError, KeyError, TypeError):
                continue
            if percentage is not None and stamp >= start:
                samples.append((stamp, percentage))
    samples.sort()
    if len(samples) < 2:
        return None
    return max(0.0, samples[-1][1] - samples[0][1])


def evaluate_listeners(listeners: dict[str, dict]) -> list[dict]:
    return [
        {
            "id": "listener_down",
            "severity": "critical",
            "lane": name,
            "detail": f"health status {data['health_status']} on port {data['port']}",
            "fix": "restart-wedged-listener",
        }
        for name, data in listeners.items()
        if not data["healthy"]
    ]


def evaluate_queue(queue: dict, now: int | None = None) -> list[dict]:
    now = now_utc() if now is None else now
    findings = []
    for row in queue.get("running", []):
        claimed = row.get("claimed_at") or 0
        age = now - int(claimed) if claimed else 0
        if claimed and age > RUNNER_TIMEOUT_SECONDS:
            findings.append(
                {
                    "id": "queue_runner_overdue",
                    "severity": "high",
                    "lane": row["profile"],
                    "repo": row["repo"],
                    "pr": row["pr"],
                    "detail": f"running {age}s, runner timeout {RUNNER_TIMEOUT_SECONDS}s",
                    "fix": "park-runaway-queue",
                }
            )
    groups: dict[tuple, int] = {}
    for row in queue.get("pending", []):
        if int(row.get("retry_at") or 0) <= now:
            key = (row["repo"], row["pr"], row["profile"])
            groups[key] = groups.get(key, 0) + 1
    for (repo, pr, profile), count in groups.items():
        if count >= PENDING_RETRY_FLOOR:
            findings.append(
                {
                    "id": "queue_retry_loop",
                    "severity": "high",
                    "lane": profile,
                    "repo": repo,
                    "pr": pr,
                    "detail": f"{count} pending rows past retry_at for one job key",
                    "fix": "park-runaway-queue",
                }
            )
    return findings


def evaluate_guards(guards: dict[str, dict]) -> list[dict]:
    return [
        {
            "id": "guard_ledger_stale",
            "severity": "high",
            "lane": name,
            "detail": f"ledger age {data['age_seconds']}s against a {data['interval']}s poll",
            "fix": "reload-guard",
        }
        for name, data in guards.items()
        if not data["fresh"]
    ]


def evaluate_quota(quota: dict | None, now: int | None = None) -> list[dict]:
    if (
        not quota
        or quota.get("remaining_percent") is None
        or not quota.get("window_end")
    ):
        return []
    now_ms = (now_utc() if now is None else now) * 1000
    end = int(quota["window_end"])
    consumed = 100.0 - float(quota["remaining_percent"])
    elapsed_percent = max(0.0, 100.0 - (end - now_ms) / (5 * 3600 * 1000) * 100.0)
    if consumed > elapsed_percent and consumed > 5.0:
        return [
            {
                "id": "quota_outpacing_window",
                "severity": "high",
                "detail": f"{consumed:.1f}% consumed at {elapsed_percent:.1f}% of the window clock",
                "fix": "launch-triage",
            }
        ]
    return []


def evaluate_capacity(
    seats: list[dict],
    outcomes: dict[str, dict],
    routed_providers: set[str] | None = None,
) -> list[dict]:
    """Report seats whose capacity is unavailable instead of silent successes.

    Three shapes of dead seat are covered: a registered provider that no
    route references and whose endpoint refuses the connection, a provider
    whose every recorded outcome since its last success is a rate limit, and
    an active routed provider whose every outcome is a non-429 failure.
    They are reported as capacity-unavailable findings so a blocked tier is
    never mistaken for a healthy one.
    """
    findings = []
    routed = routed_providers if routed_providers is not None else set()
    conditions = {
        seat["name"]: seat.get("restore_condition")
        for seat in seats
        if seat.get("restore_condition")
    }
    for seat in seats:
        probe = seat.get("probe") or {}
        if not probe.get("refused"):
            continue
        detail = (
            f"registered provider {seat['name']} is not routed and its endpoint"
            f" refused the connection: {seat['api_base_url']}"
        )
        condition = conditions.get(seat["name"])
        if condition and str(condition).lower().startswith("retired"):
            continue
        if condition:
            detail = f"{detail}. Restore condition: {condition}"
        findings.append(
            {
                "id": "capacity_provider_endpoint_refused",
                "severity": "high",
                "capacity": "unavailable",
                "provider": seat["name"],
                "endpoint": seat["api_base_url"],
                "detail": detail,
                "fix": "review-registered-not-routed-provider",
            }
        )
    for provider, data in outcomes.items():
        if data.get("all_rate_limited"):
            streak = data.get("outcomes_after_last_success", data.get("rate_limits", 0))
            if streak >= CAPACITY_RATE_LIMIT_STREAK_FLOOR:
                if data.get("last_success"):
                    detail = (
                        f"{provider} took {streak} consecutive rate limits with no"
                        f" success since {data['last_success']}"
                    )
                else:
                    detail = (
                        f"{provider} took {streak} rate limits with no success"
                        " in the scanned log window"
                    )
                condition = conditions.get(provider)
                if condition:
                    detail = f"{detail}. Restore condition: {condition}"
                findings.append(
                    {
                        "id": "capacity_tier_continuously_rate_limited",
                        "severity": "high",
                        "capacity": "unavailable",
                        "provider": provider,
                        "detail": detail,
                        "fix": "review-rate-limited-tier",
                    }
                )
        failures = data.get("failures", 0)
        attempts = data.get("attempts", 0)
        all_non_429_failures = (
            failures >= CAPACITY_RATE_LIMIT_STREAK_FLOOR
            and attempts == failures
            and data.get("successes", 0) == 0
            and data.get("rate_limits", 0) == 0
        )
        if provider in routed and all_non_429_failures:
            detail = (
                f"{provider} took {failures} failures with no success"
                " in the scanned log window"
            )
            condition = conditions.get(provider)
            if condition:
                detail = f"{detail}. Restore condition: {condition}"
            findings.append(
                {
                    "id": "capacity_tier_all_failures",
                    "severity": "high",
                    "capacity": "unavailable",
                    "provider": provider,
                    "detail": detail,
                    "fix": "review-failing-tier",
                }
            )
    return findings


def scan() -> dict:
    listeners = collect_listeners()
    queues = collect_queues()
    guards = collect_guards()
    quota = collect_quota()
    hour = datetime.now(timezone.utc).hour
    lane_rates = collect_lane_rates()
    lane_baseline = load_served_baseline()
    quota_baseline = load_quota_baseline()
    seats = collect_capacity_seats()
    routed_providers = collect_active_routed_providers()
    for seat in seats:
        if seat["local"]:
            seat["probe"] = probe_endpoint(seat["api_base_url"])
    outcomes = collect_provider_outcomes()
    findings = []
    findings.extend(evaluate_listeners(listeners))
    for lane, queue in queues.items():
        if queue.get("error"):
            findings.append(
                {
                    "id": "queue_unreadable",
                    "severity": "high",
                    "lane": lane,
                    "queue": lane,
                    "detail": queue["error"],
                    "fix": "launch-triage",
                }
            )
        for finding in evaluate_queue(queue):
            finding.setdefault("queue", lane)
            findings.append(finding)
    findings.extend(evaluate_guards(guards))
    findings.extend(evaluate_quota(quota))
    findings.extend(evaluate_lane_ood(lane_rates, lane_baseline, hour))
    findings.extend(
        evaluate_quota_ood(current_hour_quota_delta(), quota_baseline, hour)
    )
    findings.extend(evaluate_capacity(seats, outcomes, routed_providers))
    return {
        "schema_version": 1,
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "findings": findings,
        "signals": {
            "listeners": listeners,
            "queue": queues["ocr-poller"],
            "queues": queues,
            "guards": guards,
            "quota": quota,
            "lane_rates": lane_rates,
            "lane_baseline": {
                lane: {str(h): v for h, v in hours.items()}
                for lane, hours in lane_baseline.items()
            },
            "capacity_seats": seats,
            "active_routed_providers": sorted(routed_providers),
            "provider_outcomes": outcomes,
        },
    }


def park_runaway_queue(
    repo: str,
    pr: int,
    profile: str,
    yes: bool,
    queue: str = "ocr-poller",
) -> dict:
    if not yes:
        raise SystemExit("refusing to park without --yes")
    if queue not in {"ocr-poller", "openrabbit"}:
        raise SystemExit(f"unknown queue {queue}; allowed: ['ocr-poller', 'openrabbit']")
    db_path = OPENRABBIT_DB if queue == "openrabbit" else QUEUE_DB
    if not db_path.exists():
        raise SystemExit(f"queue database not found: {db_path}")
    STATE.mkdir(parents=True, exist_ok=True)
    backups = STATE / "backups"
    backups.mkdir(parents=True, exist_ok=True)
    backup_prefix = "openrabbit" if queue == "openrabbit" else "queue"
    backup = backups / f"{backup_prefix}-{now_utc()}.sqlite3"
    src_conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=30)
    dst_conn = sqlite3.connect(backup)
    try:
        src_conn.execute("PRAGMA busy_timeout=30000")
        src_conn.backup(dst_conn)
        check = dst_conn.execute("PRAGMA integrity_check").fetchone()
        if not check or check[0] != "ok":
            raise RuntimeError(f"Queue backup integrity check failed: {check}")
    except BaseException:
        dst_conn.close()
        backup.unlink(missing_ok=True)
        raise
    else:
        dst_conn.close()
    finally:
        src_conn.close()
    conn = sqlite3.connect(db_path, timeout=30)
    try:
        conn.execute("PRAGMA busy_timeout=30000")
        cur = conn.cursor()
        cur.execute("BEGIN IMMEDIATE")
        if queue == "openrabbit":
            cur.execute(
                "UPDATE jobs SET status='dead', retry_at=0, claimed_at=NULL, run_token=NULL "
                "WHERE repo=? AND pr=? AND kind=?",
                (repo, pr, profile),
            )
        else:
            cur.execute(
                "UPDATE jobs SET status='idle', retry_at=0, claimed_at=NULL, claimed_slot=NULL "
                "WHERE repo=? AND pr=? AND profile=?",
                (repo, pr, profile),
            )
        changed = cur.rowcount
        conn.commit()
    finally:
        conn.close()
    audit(
        "park_runaway_queue",
        queue=queue,
        repo=repo,
        pr=pr,
        profile=profile,
        changed=changed,
        backup=str(backup),
    )
    return {"changed": changed, "backup": str(backup), "queue": queue}


def restart_listener(service: str, yes: bool) -> dict:
    if not yes:
        raise SystemExit("refusing to restart without --yes")
    allowed = {
        "main",
        "worker",
        "auth",
        "ocr",
        "portal",
        "ocr-webhook",
        "openrabbit",
    }
    if service not in allowed:
        raise SystemExit(f"unknown service {service}; allowed: {sorted(allowed)}")
    result = subprocess.run(
        ["ccr-service-restart", service, "--wait", "5m"],
        capture_output=True,
        text=True,
        timeout=360,
        check=False,
    )
    audit("restart_listener", service=service, exit_code=result.returncode)
    return {
        "exit_code": result.returncode,
        "stdout": result.stdout.strip()[-400:],
        "stderr": result.stderr.strip()[-400:],
    }


def launch_triage(brief_file: Path, cwd: Path, profile: str, yes: bool) -> dict:
    if not yes:
        raise SystemExit("refusing to launch a worker without --yes")
    brief = brief_file.read_text(encoding="utf-8")
    if len(brief) > 8000:
        raise SystemExit("brief exceeds 8000 characters")
    STATE.mkdir(parents=True, exist_ok=True)
    output = STATE / f"triage-{now_utc()}.txt"
    command = [
        "codex-ccr-worker",
        "--cwd",
        str(cwd),
        "--read-only",
        "--timeout-profile",
        profile,
        "--output",
        str(output),
        brief,
    ]
    timeout = TRIAGE_TIMEOUT_SECONDS.get(profile, 930)
    try:
        result = subprocess.run(
            command, capture_output=True, text=True, timeout=timeout, check=False
        )
    except (OSError, subprocess.SubprocessError) as exc:
        error = f"{type(exc).__name__}: {exc}"
        audit(
            "launch_triage",
            cwd=str(cwd),
            profile=profile,
            output=str(output),
            exit_code=None,
            error=error,
        )
        return {
            "exit_code": None,
            "output": str(output),
            "stderr": "",
            "error": error,
        }
    audit(
        "launch_triage",
        cwd=str(cwd),
        profile=profile,
        output=str(output),
        exit_code=result.returncode,
    )
    return {
        "exit_code": result.returncode,
        "output": str(output),
        "stderr": result.stderr.strip()[-400:],
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog="""example:
  ccr-anomaly scan
  ccr-anomaly apply --fix park-runaway-queue --repo org/repo --pr 27 --profile p --yes

anti-pattern: hand-rolling rg over ANSI-colored CCR stderr and trusting
cumulative counters. Use the structured endpoints and recorded baselines here.""",
    )
    sub = parser.add_subparsers(dest="verb", required=True)
    sub.add_parser("scan", help="read-only anomaly scan")
    apply_parser = sub.add_parser("apply", help="apply one deterministic fix")
    apply_parser.add_argument(
        "--fix",
        required=True,
        choices=["park-runaway-queue", "restart-wedged-listener"],
    )
    apply_parser.add_argument("--repo")
    apply_parser.add_argument("--pr", type=int)
    apply_parser.add_argument("--profile")
    apply_parser.add_argument(
        "--queue",
        default="ocr-poller",
        choices=["ocr-poller", "openrabbit"],
    )
    apply_parser.add_argument("--service")
    apply_parser.add_argument("--yes", action="store_true")
    launch_parser = sub.add_parser("launch", help="launch a bounded triage worker")
    launch_parser.add_argument("--brief-file", required=True, type=Path)
    launch_parser.add_argument("--cwd", required=True, type=Path)
    launch_parser.add_argument(
        "--timeout-profile", default="quick", choices=["quick", "review", "deep"]
    )
    launch_parser.add_argument("--yes", action="store_true")
    args = parser.parse_args(argv)

    if KILL_SWITCH.exists():
        print(json.dumps({"disabled": True, "kill_switch": str(KILL_SWITCH)}))
        return 0
    if args.verb == "scan":
        print(json.dumps(scan(), indent=2, default=str))
        return 0
    if args.verb == "apply":
        if args.fix == "park-runaway-queue":
            if not (args.repo and args.pr and args.profile):
                raise SystemExit("park-runaway-queue needs --repo --pr --profile")
            print(
                json.dumps(
                    park_runaway_queue(
                        args.repo, args.pr, args.profile, args.yes, queue=args.queue
                    )
                )
            )
            return 0
        if args.fix == "restart-wedged-listener":
            if not args.service:
                raise SystemExit("restart-wedged-listener needs --service")
            print(json.dumps(restart_listener(args.service, args.yes)))
            return 0
    if args.verb == "launch":
        result = launch_triage(
            args.brief_file, args.cwd, args.timeout_profile, args.yes
        )
        print(json.dumps(result))
        return 0 if result.get("exit_code") == 0 else 1
    return 2


if __name__ == "__main__":
    sys.exit(main())
