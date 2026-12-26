#!/usr/bin/env python3
"""Centralized CCR telemetry snapshot and executable telemetry oracle.

The collector combines local CCR listener health, consumer configuration
capabilities, provider reset windows, and toolbelt state telemetry into one
JSON snapshot. It never emits provider API keys or other credential values.

Only the Python standard library is used.
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import math
import os
import shutil
import subprocess
import tempfile
from datetime import datetime, timezone
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

SCHEMA = "ccr-telemetry-hub/v1"
DEFAULT_CCR_ROOT = Path("~/.claude-code-router")
DEFAULT_STATE_ROOT = Path("~/.local/state")
DEFAULT_REPORT_PATH = "build/reports/telemetry-hub/latest.json"
LISTENERS: tuple[tuple[str, int, str], ...] = (
    ("main", 3456, "config.json"),
    ("worker", 3457, "workers.json"),
    ("reviewers", 3458, "reviewers.json"),
    ("auth", 3461, "config-auth.json"),
)
DYNAMIC_CONFIGS: tuple[str, ...] = (
    "config.json",
    "config-auth.json",
    "workers.json",
    "reviewers.json",
)
DYNAMIC_CAPABILITIES: tuple[str, ...] = (
    "hedging",
    "stickySessions",
    "dynamicOrder",
)
WATCH_TELEMETRY: tuple[str, ...] = (
    "ccr-anomaly",
    "canary-fleet",
    "harness-canary",
)
MS_PER_HOUR = 3_600_000


def _utc_now(now: datetime | None) -> datetime:
    if now is None:
        return datetime.now(tz=timezone.utc)
    if now.tzinfo is None:
        return now.replace(tzinfo=timezone.utc)
    return now


def _finding(
    finding_id: str,
    severity: str,
    section: str,
    detail: str,
) -> dict[str, str]:
    return {
        "id": finding_id,
        "severity": severity,
        "section": section,
        "detail": detail,
    }


def _read_json(path: Path) -> tuple[Any | None, str | None]:
    try:
        with path.open("r", encoding="utf-8") as handle:
            return json.load(handle), None
    except FileNotFoundError:
        return None, "missing"
    except (OSError, json.JSONDecodeError) as error:
        return None, f"{type(error).__name__}: {error}"


def _file_sha256(path: Path) -> tuple[str | None, bool]:
    try:
        digest = hashlib.sha256()
        with path.open("rb") as handle:
            for chunk in iter(lambda: handle.read(65536), b""):
                digest.update(chunk)
        return digest.hexdigest(), True
    except OSError:
        return None, False


def _parse_iso8601(value: Any) -> tuple[datetime | None, str | None]:
    if not isinstance(value, str) or not value.strip():
        return None, "missing or empty timestamp"
    text = value.strip()
    if text.endswith("Z"):
        text = f"{text[:-1]}+00:00"
    try:
        parsed = datetime.fromisoformat(text)
    except ValueError as error:
        return None, f"ValueError: {error}"
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=timezone.utc)
    return parsed, None


def _finite_number(value: Any) -> float | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    number = float(value)
    return number if math.isfinite(number) else None


def _integer_inflight(value: Any) -> int | None:
    if isinstance(value, bool) or not isinstance(value, int):
        return None
    return value


def _http_json(
    base_url: str, endpoint: str, timeout: float
) -> tuple[Any | None, str | None]:
    parsed = urlsplit(base_url)
    if parsed.scheme != "http" or not parsed.hostname:
        return (
            None,
            f"unsupported listener base URL scheme: {parsed.scheme or '<empty>'}",
        )
    connection = http.client.HTTPConnection(
        parsed.hostname, parsed.port or 80, timeout=timeout
    )
    path = (
        endpoint if parsed.path in ("", "/") else f"{parsed.path.rstrip('/')}{endpoint}"
    )
    try:
        connection.request("GET", path, headers={"Accept": "application/json"})
        response = connection.getresponse()
        body = response.read()
        if response.status != 200:
            return None, f"HTTP {response.status}"
        return json.loads(body), None
    except (OSError, http.client.HTTPException, json.JSONDecodeError) as error:
        return None, f"{type(error).__name__}: {error}"
    finally:
        connection.close()


def _repo_head(repo_root: Path) -> tuple[str | None, str | None]:
    try:
        completed = subprocess.run(  # noqa: S603
            [  # noqa: S607
                "git",
                "-C",
                str(repo_root),
                "rev-parse",
                "HEAD",
            ],
            check=False,
            capture_output=True,
            text=True,
            timeout=3.0,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        return None, f"{type(error).__name__}: {error}"
    if completed.returncode != 0:
        return None, f"git rev-parse HEAD exited {completed.returncode}"
    value = completed.stdout.strip()
    return (value, None) if value else (None, "empty git HEAD")


def _collect_listener(
    lane: str,
    port: int,
    config_file: str,
    ccr_root: Path,
    repo_head: str | None,
    base_url: str,
    live_probes: bool,
    timeout: float,
    findings: list[dict[str, str]],
) -> dict[str, Any]:
    health: Any | None = None
    usage: Any | None = None
    throughput: Any | None = None
    reachable: bool | None = None
    error: str | None = None
    if live_probes:
        health, health_error = _http_json(base_url, "/health?details=1", timeout)
        usage, usage_error = _http_json(base_url, "/v1/usage", timeout)
        throughput, throughput_error = _http_json(base_url, "/v1/throughput", timeout)
        secondary_errors = [item for item in (usage_error, throughput_error) if item]
        reachable = health is not None
        if health_error:
            reachable = False
            error = health_error
            findings.append(
                _finding(
                    "listener_unreachable",
                    "error",
                    "listeners",
                    f"{lane} listener at {base_url} is unreachable: {error}",
                )
            )
        elif secondary_errors:
            findings.append(
                _finding(
                    "secondary_probe_failed",
                    "warn",
                    "listeners",
                    f"{lane} listener at {base_url} is reachable, but secondary probes failed: "
                    + "; ".join(secondary_errors),
                )
            )

    policy_sha256 = health.get("policy_sha256") if isinstance(health, dict) else None
    build_sha = health.get("build_sha") if isinstance(health, dict) else None
    consumer_config, consumer_error = _read_json(ccr_root / config_file)
    expected_policy_sha256 = None
    consumer_policy_present = False
    if isinstance(consumer_config, dict) and isinstance(
        consumer_config.get("Router"), dict
    ):
        router = consumer_config["Router"]
        if "policySha256" in router:
            consumer_policy_present = True
            value = router["policySha256"]
            expected_policy_sha256 = value if isinstance(value, str) else None
    fallback_path = ccr_root / "fallback-policy.json"
    fallback_policy_exists = fallback_path.is_file()
    fallback_policy_sha256, _ = _file_sha256(fallback_path)

    if live_probes and reachable:
        if not consumer_policy_present:
            expected_policy_sha256 = None
            if isinstance(policy_sha256, str):
                findings.append(
                    _finding(
                        "listener_policy_sha256_mismatch",
                        "error",
                        "listeners",
                        f"{lane} listener policy {policy_sha256} is present, but {config_file} "
                        "omits Router.policySha256",
                    )
                )
        elif not isinstance(policy_sha256, str):
            findings.append(
                _finding(
                    "listener_policy_sha256_mismatch",
                    "error",
                    "listeners",
                    f"{config_file} expects policy {expected_policy_sha256}, but the {lane} "
                    "listener does not report a policy digest",
                )
            )
        elif expected_policy_sha256 != policy_sha256:
            findings.append(
                _finding(
                    "listener_policy_sha256_mismatch",
                    "error",
                    "listeners",
                    f"{lane} listener policy {policy_sha256} does not match {config_file} "
                    f"policy {expected_policy_sha256}",
                )
            )
    if (
        live_probes
        and reachable
        and isinstance(build_sha, str)
        and repo_head is not None
        and not (repo_head.startswith(build_sha) or build_sha == repo_head)
    ):
        findings.append(
            _finding(
                "listener_build_sha_mismatch",
                "warn",
                "listeners",
                f"{lane} listener build {build_sha} does not match repository HEAD {repo_head}",
            )
        )
    return {
        "lane": lane,
        "port": port,
        "config_file": config_file,
        "base_url": base_url,
        "reachable": reachable,
        "error": error,
        "policy_sha256": policy_sha256,
        "build_sha": build_sha,
        "expected_policy_sha256": expected_policy_sha256,
        "consumer_policy_present": consumer_policy_present,
        "consumer_config_error": consumer_error,
        "fallback_policy_exists": fallback_policy_exists,
        "fallback_policy_sha256": fallback_policy_sha256,
        "usage": usage,
        "throughput": throughput,
    }


def _collect_listeners(
    ccr_root: Path,
    repo_root: Path,
    now: datetime,
    listener_base_urls: dict[str, str] | None,
    live_probes: bool,
    timeout: float,
    findings: list[dict[str, str]],
) -> list[dict[str, Any]]:
    del now
    repo_head = _repo_head(repo_root)[0] if live_probes else None
    base_urls = listener_base_urls or {}
    return [
        _collect_listener(
            lane,
            port,
            config_file,
            ccr_root,
            repo_head,
            base_urls.get(lane, f"http://127.0.0.1:{port}"),
            live_probes,
            timeout,
            findings,
        )
        for lane, port, config_file in LISTENERS
    ]


def _collect_dynamic_capabilities(
    ccr_root: Path,
    findings: list[dict[str, str]],
) -> dict[str, Any]:
    configs: dict[str, Any] = {}
    for config_name in DYNAMIC_CONFIGS:
        config, error = _read_json(ccr_root / config_name)
        router = config.get("Router") if isinstance(config, dict) else None
        capabilities = {
            key: isinstance(router, dict) and key in router
            for key in DYNAMIC_CAPABILITIES
        }
        omitted = [key for key, present in capabilities.items() if not present]
        if error == "missing":
            findings.append(
                _finding(
                    "config_missing",
                    "error",
                    "dynamic_capabilities",
                    f"required CCR consumer config is missing: {config_name}",
                )
            )
        if omitted:
            findings.append(
                _finding(
                    "dynamic_capability_omitted",
                    "error",
                    "dynamic_capabilities",
                    f"{config_name} omits Router capability keys: {', '.join(omitted)}",
                )
            )
        configs[config_name] = {
            "exists": config is not None,
            "error": error,
            "router_present": isinstance(router, dict),
            "capabilities": capabilities,
            "omitted": omitted,
        }

    provider_max_inflight: dict[str, int | None] = {"zai": None, "minimax": None}
    for config_name in DYNAMIC_CONFIGS:
        config, _ = _read_json(ccr_root / config_name)
        providers = config.get("Providers") if isinstance(config, dict) else None
        if not isinstance(providers, list):
            continue
        for provider in providers:
            if not isinstance(provider, dict):
                continue
            name = provider.get("name")
            if name in provider_max_inflight:
                value = _integer_inflight(provider.get("maxInflight"))
                if value is not None or provider_max_inflight[name] is None:
                    provider_max_inflight[name] = value
    return {
        "configs": configs,
        "provider_max_inflight": provider_max_inflight,
    }


def _collect_zai_quota(
    repo_root: Path,
    now: datetime,
    max_age_seconds: float,
    findings: list[dict[str, str]],
) -> dict[str, Any]:
    path = repo_root / "build/reports/zai-quota-watch/latest.json"
    data, error = _read_json(path)
    if data is None:
        findings.append(
            _finding(
                "quota_snapshot_missing",
                "warn",
                "quota_and_reset_cards",
                f"Z.AI quota snapshot is missing: {path}",
            )
        )
        return {
            "path": str(path),
            "exists": False,
            "error": error,
            "data": None,
            "fresh": None,
        }
    if not isinstance(data, dict):
        return {
            "path": str(path),
            "exists": True,
            "error": "not an object",
            "data": None,
            "fresh": None,
        }

    captured_at = data.get("captured_at")
    fresh = None
    if isinstance(captured_at, (int, float)) and not isinstance(captured_at, bool):
        try:
            captured_dt = datetime.fromtimestamp(captured_at / 1000, tz=timezone.utc)
            age = (now - captured_dt).total_seconds()
            fresh = age <= max_age_seconds
        except (OverflowError, OSError, ValueError):
            findings.append(
                _finding(
                    "quota_snapshot_invalid_timestamp",
                    "error",
                    "quota_and_reset_cards",
                    f"Z.AI quota snapshot has invalid captured_at: {captured_at!r}",
                )
            )
        else:
            if not fresh:
                findings.append(
                    _finding(
                        "quota_snapshot_stale",
                        "warn",
                        "quota_and_reset_cards",
                        f"Z.AI quota snapshot age {age:.1f}s exceeds {max_age_seconds:.1f}s",
                    )
                )
    return {
        "path": str(path),
        "exists": True,
        "error": None,
        "data": data,
        "fresh": fresh,
    }


def _modelctl_json(command: str, timeout: float) -> tuple[Any | None, str | None]:
    executable = shutil.which("modelctl")
    if executable is None:
        return None, "modelctl binary not found"
    try:
        completed = subprocess.run(  # noqa: S603
            [executable, command, "--provider", "minimax", "--json"],
            check=False,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        return None, f"{type(error).__name__}: {error}"
    if completed.returncode != 0:
        return None, f"modelctl exited {completed.returncode}"
    try:
        return json.loads(completed.stdout), None
    except json.JSONDecodeError as error:
        return None, f"JSONDecodeError: {error}"


def _collect_minimax(
    usage_path: Path | None,
    status_path: Path | None,
    live_probes: bool,
    timeout: float,
) -> dict[str, Any]:
    usage, usage_source = (None, "not requested")
    status, status_source = (None, "not requested")
    if usage_path is None:
        if live_probes:
            usage, error = _modelctl_json("usage", timeout)
            usage_source = error or "modelctl"
    else:
        usage, error = _read_json(usage_path)
        usage_source = error or str(usage_path)
    if status_path is None:
        if live_probes:
            status, error = _modelctl_json("status", timeout)
            status_source = error or "modelctl"
    else:
        status, error = _read_json(status_path)
        status_source = error or str(status_path)
    return {
        "usage": usage,
        "status": status,
        "usage_source": usage_source,
        "status_source": status_source,
    }


def _hours_until(epoch_ms: Any, now_ms: int) -> float | None:
    if isinstance(epoch_ms, bool) or not isinstance(epoch_ms, (int, float)):
        return None
    value = float(epoch_ms)
    if not math.isfinite(value):
        return None
    return round((value - now_ms) / MS_PER_HOUR, 4)


def _expires_values(value: Any) -> list[float]:
    values = value if isinstance(value, list) else [value]
    return [
        float(item)
        for item in values
        if isinstance(item, (int, float)) and not isinstance(item, bool)
    ]


def _collect_reset_cards(
    zai: dict[str, Any],
    minimax: dict[str, Any],
    now_ms: int,
    findings: list[dict[str, str]],
) -> dict[str, Any]:
    zai_data = zai.get("data")
    zai_data = zai_data if isinstance(zai_data, dict) else {}
    usage = minimax.get("usage")
    usage = usage if isinstance(usage, dict) else {}
    entries: list[Any] = []
    if isinstance(usage.get("entries"), list):
        entries = usage["entries"]
    interval_end: float | None = None
    weekly_end: float | None = None
    for entry in entries:
        if not isinstance(entry, dict):
            continue
        entry_id = str(entry.get("id", "")).lower()
        window_end = entry.get("window_end")
        if interval_end is None and entry_id in ("general", "interval"):
            interval_end = window_end if isinstance(window_end, (int, float)) else None
        if weekly_end is None and "week" in entry_id:
            weekly_end = window_end if isinstance(window_end, (int, float)) else None

    t_5h = zai_data.get("end_time")
    t_5h = interval_end if t_5h is None else t_5h
    t_weekly = zai_data.get("weekly_end_time")
    t_weekly = weekly_end if t_weekly is None else t_weekly
    status = minimax.get("status")
    status = status if isinstance(status, dict) else {}
    windows: list[Any] = []
    if isinstance(status.get("windows"), list):
        windows = status["windows"]
    card_expires: list[float] = []
    for window in windows:
        if isinstance(window, dict):
            card_expires.extend(_expires_values(window.get("expires_at")))
    t_card = min(card_expires) if card_expires else None
    t_5h_hours = _hours_until(t_5h, now_ms)
    t_weekly_hours = _hours_until(t_weekly, now_ms)
    t_card_hours = _hours_until(t_card, now_ms)
    margin = None
    margin_values: list[float] = []
    for label, value in (("card expiry", t_card), ("weekly end", t_weekly)):
        if value is None:
            continue
        if isinstance(value, bool) or not isinstance(value, (int, float)) or not math.isfinite(float(value)):
            findings.append(
                _finding(
                    "reset_card_invalid_timestamp",
                    "error",
                    "quota_and_reset_cards",
                    f"MiniMax card margin unavailable: {label} is not a finite numeric timestamp: {value!r}",
                )
            )
            margin_values = []
            break
        margin_values.append(float(value))
    if len(margin_values) == 2:
        margin = round((margin_values[0] - margin_values[1]) / MS_PER_HOUR, 4)
    return {
        "t_5h_hours": t_5h_hours,
        "t_weekly_hours": t_weekly_hours,
        "t_card_hours": t_card_hours,
        "card_margin_after_weekly_hours": margin,
    }


def _read_jsonl(path: Path) -> tuple[list[dict[str, Any]], str | None]:
    records: list[dict[str, Any]] = []
    try:
        with path.open("r", encoding="utf-8") as handle:
            for line in handle:
                try:
                    record = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if isinstance(record, dict):
                    records.append(record)
    except FileNotFoundError:
        return [], "missing"
    except OSError as error:
        return [], f"{type(error).__name__}: {error}"
    return records, None


def _jsonl_timing(
    records: list[dict[str, Any]], now: datetime
) -> tuple[str | None, float | None, bool]:
    newest: datetime | None = None
    latest_text: str | None = None
    for record in records:
        parsed, _ = _parse_iso8601(record.get("ts"))
        if parsed is not None and (newest is None or parsed > newest):
            newest = parsed
            latest_text = str(record.get("ts"))
    if newest is None:
        return None, None, False
    age = max((now - newest).total_seconds(), 0.0)
    return latest_text, age, True


def _collect_external_telemetry(
    state_root: Path,
    now: datetime,
    watch_max_age_seconds: float,
    jsonl_max_age_seconds: float,
    findings: list[dict[str, str]],
) -> dict[str, Any]:
    watches: dict[str, Any] = {}
    for name in WATCH_TELEMETRY:
        path = state_root / "telemetry-watch" / f"{name}.json"
        wrapper, error = _read_json(path)
        if wrapper is None:
            findings.append(
                _finding(
                    "telemetry_watch_missing",
                    "error",
                    "external_telemetry",
                    f"telemetry watch file is missing: {path}",
                )
            )
            watches[name] = {
                "path": str(path),
                "exists": False,
                "error": error,
                "fresh": None,
            }
            continue
        if not isinstance(wrapper, dict):
            findings.append(
                _finding(
                    "telemetry_watch_invalid",
                    "error",
                    "external_telemetry",
                    f"{name} telemetry watch is not an object: {path}",
                )
            )
            watches[name] = {
                "path": str(path),
                "exists": True,
                "error": "not an object",
                "fresh": None,
            }
            continue
        healthy = wrapper.get("ok") is True
        if not healthy:
            findings.append(
                _finding(
                    "telemetry_watch_unhealthy",
                    "error",
                    "external_telemetry",
                    f"{name} telemetry watch is unhealthy with exit code {wrapper.get('exit_code')}",
                )
            )
        recorded, _ = _parse_iso8601(wrapper.get("recorded_at"))
        age = None
        fresh = None
        if recorded is not None:
            age = max((now - recorded).total_seconds(), 0.0)
            fresh = age <= watch_max_age_seconds
            if not fresh:
                findings.append(
                    _finding(
                        "telemetry_watch_stale",
                        "error",
                        "external_telemetry",
                        f"{name} telemetry watch age {age:.1f}s exceeds {watch_max_age_seconds:.1f}s",
                    )
                )
        else:
            findings.append(
                _finding(
                    "telemetry_watch_invalid",
                    "error",
                    "external_telemetry",
                    f"{name} telemetry watch is missing a valid recorded_at timestamp: {path}",
                )
            )
        watches[name] = {
            "path": str(path),
            "exists": True,
            "error": None,
            "ok": healthy,
            "exit_code": wrapper.get("exit_code"),
            "recorded_at": wrapper.get("recorded_at"),
            "age_seconds": round(age, 6) if age is not None else None,
            "fresh": fresh,
        }

    jsonl_specs: tuple[tuple[str, str, str], ...] = (
        ("toolbelt_telemetry", "toolbelt-telemetry/events.jsonl", "toolbelt_telemetry"),
        ("turn_audit", "turn-audit/events.jsonl", "turn_audit"),
        ("ccr_flag_watch", "ccr-flag-watch/events.jsonl", "ccr_flag_watch"),
    )
    streams: dict[str, Any] = {}
    for key, relative_path, prefix in jsonl_specs:
        path = state_root / relative_path
        records, error = _read_jsonl(path)
        latest_ts, age_seconds, has_time = _jsonl_timing(records, now)
        fresh = (
            has_time
            and age_seconds is not None
            and age_seconds <= jsonl_max_age_seconds
        )
        if error == "missing":
            findings.append(
                _finding(
                    f"{prefix}_missing",
                    "warn",
                    "external_telemetry",
                    f"JSONL telemetry file is missing: {path}",
                )
            )
        elif error is not None:
            findings.append(
                _finding(
                    f"{prefix}_unreadable",
                    "warn",
                    "external_telemetry",
                    f"JSONL telemetry file is unreadable ({error}): {path}",
                )
            )
        elif records and not has_time:
            findings.append(
                _finding(
                    f"{prefix}_invalid_timestamp",
                    "warn",
                    "external_telemetry",
                    f"JSONL telemetry has records but no valid timestamps: {path}",
                )
            )
        elif has_time and not fresh and age_seconds is not None:
            findings.append(
                _finding(
                    f"{prefix}_stale",
                    "warn",
                    "external_telemetry",
                    f"JSONL telemetry age {age_seconds:.1f}s exceeds {jsonl_max_age_seconds:.1f}s",
                )
            )
        stream: dict[str, Any] = {
            "path": str(path),
            "exists": error != "missing",
            "error": error,
            "records": len(records),
            "latest_ts": latest_ts,
            "age_seconds": round(age_seconds, 6) if age_seconds is not None else None,
            "fresh": fresh,
        }
        if key == "toolbelt_telemetry":
            tools = sorted(
                {str(record.get("tool")) for record in records if "tool" in record}
            )
            stream["distinct_tool_count"] = len(tools)
            stream["distinct_tools"] = tools
        if key == "turn_audit":
            degraded = sum(
                record.get("action") == "midturn_degraded" for record in records
            )
            stream["midturn_degraded_count"] = degraded
            stream["midturn_degraded_ratio"] = (
                degraded / len(records) if records else None
            )
        streams[key] = stream
    return {"watches": watches, "streams": streams}


def collect_snapshot(
    *,
    ccr_root: Path | str = DEFAULT_CCR_ROOT,
    state_root: Path | str = DEFAULT_STATE_ROOT,
    repo_root: Path | str = Path(__file__).resolve().parent.parent,
    now: datetime | None = None,
    listener_base_urls: dict[str, str] | None = None,
    live_probes: bool = True,
    listener_timeout_seconds: float = 3.0,
    minimax_usage_json: Path | str | None = None,
    minimax_status_json: Path | str | None = None,
    watch_max_age_seconds: int = 3600,
    jsonl_max_age_seconds: int = 86400,
) -> dict[str, Any]:
    """Build the complete telemetry snapshot without exposing credentials."""
    current_time = _utc_now(now)
    now_ms = int(current_time.timestamp() * 1000)
    ccr = Path(ccr_root).expanduser()
    state = Path(state_root).expanduser()
    repo = Path(repo_root).expanduser()
    findings: list[dict[str, str]] = []
    listeners = _collect_listeners(
        ccr,
        repo,
        current_time,
        listener_base_urls,
        live_probes,
        listener_timeout_seconds,
        findings,
    )
    dynamic_capabilities = _collect_dynamic_capabilities(ccr, findings)
    zai_quota = _collect_zai_quota(repo, current_time, watch_max_age_seconds, findings)
    minimax = _collect_minimax(
        Path(minimax_usage_json).expanduser() if minimax_usage_json else None,
        Path(minimax_status_json).expanduser() if minimax_status_json else None,
        live_probes,
        listener_timeout_seconds,
    )
    reset_cards = _collect_reset_cards(zai_quota, minimax, now_ms, findings)
    external_telemetry = _collect_external_telemetry(
        state,
        current_time,
        watch_max_age_seconds,
        jsonl_max_age_seconds,
        findings,
    )
    findings.sort(
        key=lambda item: (item["severity"], item["section"], item["id"], item["detail"])
    )
    return {
        "schema": SCHEMA,
        "generated_at": current_time.isoformat(),
        "ok": not any(item["severity"] == "error" for item in findings),
        "repo_root": str(repo),
        "ccr_root": str(ccr),
        "state_root": str(state),
        "listeners": listeners,
        "dynamic_capabilities": dynamic_capabilities,
        "quota_and_reset_cards": {
            "zai": zai_quota,
            "minimax": minimax,
            "reset_cards": reset_cards,
        },
        "external_telemetry": external_telemetry,
        "findings": findings,
    }


def _write_json_atomically(path: Path, value: Any) -> None:
    destination = path.expanduser()
    destination.parent.mkdir(parents=True, exist_ok=True)
    temporary_name: str | None = None
    try:
        with tempfile.NamedTemporaryFile(
            "w",
            encoding="utf-8",
            dir=destination.parent,
            prefix=f".{destination.name}.",
            suffix=".tmp",
            delete=False,
        ) as handle:
            temporary_name = handle.name
            json.dump(value, handle, indent=2, sort_keys=False)
            handle.write("\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temporary_name, destination)
        temporary_name = None
    finally:
        if temporary_name is not None:
            Path(temporary_name).unlink(missing_ok=True)


def _summary(snapshot: dict[str, Any]) -> str:
    listener_summary = ", ".join(
        f"{item['lane']}={item['reachable']}" for item in snapshot["listeners"]
    )
    reset_cards = snapshot["quota_and_reset_cards"]["reset_cards"]
    return "\n".join(
        [
            f"snapshot={snapshot['schema']} generated_at={snapshot['generated_at']}",
            f"ok={snapshot['ok']} listeners {listener_summary}",
            f"reset_cards T_5h={reset_cards['t_5h_hours']}h T_wk={reset_cards['t_weekly_hours']}h "
            f"T_card={reset_cards['t_card_hours']}h",
            f"findings={len(snapshot['findings'])}",
        ]
    )


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--json", action="store_true", help="print the full JSON snapshot"
    )
    parser.add_argument(
        "--check", action="store_true", help="exit 1 when an error finding exists"
    )
    parser.add_argument(
        "--write-report",
        nargs="?",
        const=DEFAULT_REPORT_PATH,
        default=None,
        dest="report_path",
        help="write the JSON report to a path",
    )
    parser.add_argument(
        "--output", dest="report_path", help="alias for --write-report PATH"
    )
    parser.add_argument("--ccr-root", type=Path, default=DEFAULT_CCR_ROOT)
    parser.add_argument("--state-root", type=Path, default=DEFAULT_STATE_ROOT)
    parser.add_argument(
        "--repo-root", type=Path, default=Path(__file__).resolve().parent.parent
    )
    parser.add_argument("--no-live-probes", action="store_true")
    parser.add_argument("--minimax-usage-json", type=Path)
    parser.add_argument("--minimax-status-json", type=Path)
    parser.add_argument("--watch-max-age-seconds", type=int, default=3600)
    parser.add_argument("--jsonl-max-age-seconds", type=int, default=86400)
    parser.add_argument("--listener-timeout-seconds", type=float, default=3.0)
    return parser


def main(argv: list[str] | None = None) -> int:
    """Run the telemetry oracle CLI and return its process exit code."""
    args = _parser().parse_args(argv)
    snapshot = collect_snapshot(
        ccr_root=args.ccr_root,
        state_root=args.state_root,
        repo_root=args.repo_root,
        listener_base_urls=None,
        live_probes=not args.no_live_probes,
        listener_timeout_seconds=args.listener_timeout_seconds,
        minimax_usage_json=args.minimax_usage_json,
        minimax_status_json=args.minimax_status_json,
        watch_max_age_seconds=args.watch_max_age_seconds,
        jsonl_max_age_seconds=args.jsonl_max_age_seconds,
    )
    if args.report_path is not None:
        _write_json_atomically(Path(args.report_path), snapshot)
    print(
        json.dumps(snapshot, indent=2, sort_keys=False)
        if args.json
        else _summary(snapshot)
    )
    if args.check and any(item["severity"] == "error" for item in snapshot["findings"]):
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
