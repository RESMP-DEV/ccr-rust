#!/usr/bin/env python3
"""Detect prompt-only JSON contracts and prove whether a CCR route enforces one.

Two failure modes recur around CCR and structured output:

* A client asks for JSON in the prompt, parses the reply, and assumes the
  router enforced a schema. CCR forwards ``response_format`` only on native
  OpenAI passthrough routes; the Anthropic Messages translation drops it.
  A prompt-only client on a schema-capable route is leaving free enforcement
  on the table, and a client that requests ``response_format`` on a
  translating route is silently losing it.
* A requested ``provider,model`` can be served by a fallback tier, so the
  model that actually answers, and therefore the enforcement behavior, can
  differ from the pin.

``probe`` settles the route question with a contradictory-prompt probe: the
schema requires nonce keys while the prompt asks for different keys. If the
reply carries the schema keys, ``response_format`` was enforced; if it carries
the prompt keys, the model merely followed the prompt. ``scan`` finds client
call sites and classifies their JSON contract, and ``audit`` combines both.
"""

from __future__ import annotations

import argparse
import bisect
import http.client
import json
import re
import secrets
import sys
import time
import urllib.error
import urllib.request
from collections import Counter
from datetime import datetime, timezone
from pathlib import Path
from urllib.parse import urlparse

SCHEMA = "ccr.json-contract-audit/v1"


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    """Refuse redirects so an Authorization header never crosses an origin."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


_OPENER = urllib.request.build_opener(_NoRedirect)

# An explicit LLM HTTP endpoint or SDK entry point.
CALL_SITE = re.compile(
    r"(?:/v1/chat/completions|/v1/messages|/v1/responses|"
    r"chat\.completions\.create|messages\.create|responses\.create|"
    r"\b(?:Async)?OpenAI\s*\(|\bAnthropic\s*\(|"
    r"\bcomplete_validated\b|\bcomplete_once\b|\bconversation_validated\b|\bllm\.complete\b)",
    re.IGNORECASE,
)
SCHEMA_MARKER = re.compile(r"json_schema", re.IGNORECASE)
JSON_OBJECT_MARKER = re.compile(r"json_object", re.IGNORECASE)
TOOL_MARKER = re.compile(
    r"tool_choice|\"tools\"\s*:|'tools'\s*:|\btools\s*=\s*\[|function\b[^\n]{0,80}parameters",
    re.IGNORECASE,
)
PROMPT_JSON = re.compile(
    r"(?is)(?:\breturn\b|\boutput\b|\bemit\b|\brespond\b|\breply\b|\banswer with\b).{0,200}?\bjson\b"
    r"|\bjson only\b|\ball json\b"
    r"|\bonly the json\b|\bno prose\b|\bno code fences\b|\bno markdown fences\b"
)
PARSE = re.compile(
    r"json\.loads|json\.load\b|JSON\.parse|serde_json::from_str|serde_json::from_slice|"
    r"from_str\s*::<|json\.unmarshal|json\.decode|json\.parse|\bparse_json\b|\bparse_response\b",
    re.IGNORECASE,
)
VALIDATE = re.compile(
    r"retry|retries|attempt|validate|validator|backoff|complete_validated|"
    r"max_attempts|try\s*:|except\b|catch\b|unwrap_or_else",
    re.IGNORECASE,
)

KIND_SCHEMA = "response_format_json_schema"
KIND_JSON_OBJECT = "response_format_json_object"
KIND_TOOL = "native_tool_schema"
KIND_PROMPT_ONLY = "prompt_only"
KIND_MIXED = "mixed"
KIND_NONE = "none"

MARKERS = {
    "prompt_contracts": PROMPT_JSON,
    "call_sites": CALL_SITE,
    "json_schema_requests": SCHEMA_MARKER,
    "json_object_requests": JSON_OBJECT_MARKER,
    "tool_contracts": TOOL_MARKER,
    "parsers": PARSE,
    "validators": VALIDATE,
}

SKIP_DIRS = {
    ".git",
    ".worktrees",
    "__pycache__",
    "node_modules",
    "target",
    "vendor",
    ".venv",
    "venv",
    "build",
    "dist",
}
CODE_SUFFIXES = {
    ".py",
    ".rs",
    ".ts",
    ".tsx",
    ".js",
    ".jsx",
    ".go",
    ".rb",
    ".java",
    ".kt",
    ".swift",
    ".sh",
    ".bash",
}
TEST_PATH_PARTS = {"test", "tests", "testdata", "__tests__", "spec"}
MAX_FILE_BYTES = 1_048_576
MAX_MATCHES_PER_FILE = 3


def _now() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def _line_of(starts: list[int], pos: int) -> int:
    return bisect.bisect_right(starts, pos)


def _line_starts(text: str) -> list[int]:
    """Offsets of every line start, so a position maps to a line in O(log n)."""
    starts = [0]
    for index, char in enumerate(text):
        if char == "\n":
            starts.append(index + 1)
    return starts


def _snippet(text: str, pos: int, width: int = 100) -> str:
    start = text.rfind("\n", 0, pos) + 1
    end = text.find("\n", pos)
    if end == -1:
        end = len(text)
    return text[start:end].strip()[:width]


STRING_LITERAL = re.compile(
    r'"""(?:\\.|[^\\])*?"""|\'\'\'(?:\\.|[^\\])*?\'\'\'|'
    r"`(?:\\.|[^`\\])*`|"
    r'"(?:\\.|[^"\\\n])*"|\'(?:\\.|[^\'\\\n])*\'',
    re.S,
)


def _string_spans(text: str) -> list[tuple[int, int]]:
    return [(match.start(), match.end()) for match in STRING_LITERAL.finditer(text)]


def _enclosing_span(
    start: int,
    end: int,
    spans: list[tuple[int, int]],
    span_starts: list[int],
) -> tuple[int, int] | None:
    index = bisect.bisect_right(span_starts, start) - 1
    if index < 0:
        return None
    span_start, span_end = spans[index]
    if span_start <= start and end <= span_end:
        return span_start, span_end
    return None


def _line_offsets(text: str, pos: int) -> tuple[int, int]:
    start = text.rfind("\n", 0, pos) + 1
    end = text.find("\n", pos)
    if end == -1:
        end = len(text)
    return start, end


def _code_outside_spans(
    text: str,
    line_start: int,
    line_end: int,
    spans: list[tuple[int, int]],
    span_starts: list[int],
) -> str:
    """Return the line's code with every string literal removed."""
    pieces: list[str] = []
    cursor = line_start
    index = max(0, bisect.bisect_right(span_starts, line_start) - 1)
    for span_start, span_end in spans[index:]:
        if span_end <= line_start or span_start >= line_end:
            continue
        if span_start > cursor:
            pieces.append(text[cursor:span_start])
        cursor = max(cursor, span_end)
    if cursor < line_end:
        pieces.append(text[cursor:line_end])
    return " ".join(pieces)


def _last_code_line_before(
    text: str, line_start: int, spans: list[tuple[int, int]], span_starts: list[int]
) -> str:
    """Return the last non-blank code line before the current line."""
    window_start = max(0, line_start - 400)
    code = _code_outside_spans(text, window_start, line_start, spans, span_starts)
    code = re.sub(r"(?://|#).*$", "", code, flags=re.MULTILINE)
    lines = [line for line in code.splitlines() if line.strip()]
    return lines[-1] if lines else ""


def _overlaps_interpolation(
    text: str, span_start: int, span_end: int, match_start: int, match_end: int
) -> bool:
    """True when a template-literal match overlaps a ${...} expression."""
    index = span_start
    while True:
        start = text.find("${", index, span_end)
        if start == -1:
            return False
        depth = 0
        end = start
        while end < span_end:
            char = text[end]
            if char == "{":
                depth += 1
            elif char == "}":
                depth -= 1
                if depth == 0:
                    end += 1
                    break
            end += 1
        if end > span_end:
            return False
        if match_start < end and match_end > start:
            return True
        index = end


def _prompt_like(
    text: str,
    pos: int,
    match_text: str,
    spans: list[tuple[int, int]],
    span_starts: list[int],
) -> bool:
    """A JSON instruction is prompt evidence only in prompt-shaped context.

    The match may sit on a continuation line of a multi-line prompt string, so
    the line itself can lack quotes. Comments and error or assertion messages
    are excluded; then either the line or a window around the match must look
    like a prompt.
    """
    line_start, line_end = _line_offsets(text, pos)
    line = text[line_start:line_end]
    stripped = line.lstrip()
    if stripped.startswith(("//", "#", "--")):
        return False
    if re.search(r"--output-format", line, re.IGNORECASE):
        return False
    code = re.sub(
        r"(?://|#).*$",
        "",
        _code_outside_spans(text, line_start, line_end, spans, span_starts),
    )
    span = _enclosing_span(pos, pos + len(match_text), spans, span_starts)
    if span is not None:
        # A split instruction is prompt text only inside a multi-line
        # literal. A mispaired quote in shell or a Rust lifetime must not
        # turn a cross-line code match into prompt evidence.
        if "\n" in match_text and "\n" not in text[span[0] : span[1]]:
            return False
        if text[span[0]] == "`" and _overlaps_interpolation(
            text, span[0], span[1], pos, pos + len(match_text)
        ):
            return False
        before_code = re.sub(
            r"(?://|#).*$",
            "",
            _code_outside_spans(text, line_start, span[0], spans, span_starts),
        )
        before_code = re.sub(r"(?<![A-Za-z0-9_])[A-Za-z]{1,2}$", "", before_code)
        if re.search(
            r"\b(?:bail|anyhow|ensure)\s*!|\bErr\s*\(|\bassert(?:_eq|_ne)?\s*!"
            r"|\bpanic\s*!|\bexpect\s*\(|\bunwrap\b",
            before_code,
            re.IGNORECASE,
        ):
            return False
        # A string that is the value of a quoted Content-Type key is a
        # header, not a prompt, even though it sits inside a string span.
        before = text[max(0, span[0] - 120) : span[0]]
        raw_tail = before.rsplit("\n", 1)[-1]
        if re.search(r"""["']content-type["']\s*:\s*$""", raw_tail, re.IGNORECASE):
            return False
        if re.search(
            r"\b(?:ERROR|ERR|error)\b\s*(?::|=)", before_code, re.IGNORECASE
        ) or re.search(r"\b\w*error\w*\s*!?\s*\(\s*$", before_code, re.IGNORECASE):
            return False
        if not before_code.strip():
            last = _last_code_line_before(text, line_start, spans, span_starts)
            if (
                re.search(
                    r"\b(?:bail|anyhow|ensure)\s*!|\bErr\s*\(|\bassert(?:_eq|_ne)?\s*!"
                    r"|\bpanic\s*!|\bexpect\s*\(|\bunwrap\b",
                    last,
                    re.IGNORECASE,
                )
                or re.search(r"\b\w*error\w*\s*!?\s*\(\s*$", last, re.IGNORECASE)
            ) and not re.search(r"\b(?:except|catch)\b", last, re.IGNORECASE):
                return False
            if re.search(
                r"\b(?:ERROR|ERR|error)\b\s*(?::|=)", last, re.IGNORECASE
            ) and not re.search(r"\b(?:except|catch)\b", last, re.IGNORECASE):
                return False
        return True
    if re.search(
        r"\b(?:bail|anyhow|ensure)\s*!|\bErr\s*\(|\bassert(?:_eq|_ne)?\s*!"
        r"|\bpanic\s*!|\bexpect\s*\(|\bunwrap\b|\berror\b",
        code,
        re.IGNORECASE,
    ):
        return False
    if "\n" in match_text:
        return False
    if re.search(r"content-type|application/json", match_text, re.IGNORECASE):
        return False
    if re.search(
        r"""["']content-type["']\s*:|["']application/json["']""",
        line,
        re.IGNORECASE,
    ):
        return False
    outside = code
    if re.search(
        r"\.json\b|serde_json|json!|to_string|from_str|Value::|\bparse\b|\bparser\b",
        outside,
        re.IGNORECASE,
    ):
        return False
    if any(quote in line for quote in "\"'"):
        return True
    if re.search(r"\bprompt\b|\bmessages\b|\bsystem\b|\bcontent\b|format!", line, re.I):
        return True
    context = text[max(0, pos - 300) : min(len(text), pos + 300)]
    return bool(
        re.search(
            r'"""|\'\'\'|\bprompt\b|\bmessages\b|\bsystem\b|\bcontent\b',
            context,
            re.I,
        )
    )


TEST_FILE_PATTERNS = (
    re.compile(r"^test_.*\.(py|rb|sh)$"),
    re.compile(r".*_test\.(py|rb|go|rs|swift|kt)$"),
    re.compile(r".*\.(test|spec)\.(ts|tsx|js|jsx)$"),
    re.compile(r"^Test.*\.java$"),
)


def _is_test_filename(name: str) -> bool:
    return any(pattern.match(name) for pattern in TEST_FILE_PATTERNS)


def _iter_code_files(root: Path, include_tests: bool):
    for path in sorted(root.rglob("*")):
        if not path.is_file() or path.suffix not in CODE_SUFFIXES:
            continue
        try:
            rel_parts = path.relative_to(root).parts
        except ValueError:
            continue
        if any(part in SKIP_DIRS for part in rel_parts):
            continue
        if not include_tests:
            if any(part.lower() in TEST_PATH_PARTS for part in rel_parts[:-1]):
                continue
            if _is_test_filename(path.name):
                continue
        try:
            if path.stat().st_size > MAX_FILE_BYTES:
                continue
        except OSError:
            continue
        yield path


def scan_text(text: str) -> dict[str, list[dict]]:
    """Return marker evidence for one file, capped per marker."""
    found: dict[str, list[dict]] = {}
    spans = _string_spans(text)
    span_starts = [span_start for span_start, _ in spans]
    starts = _line_starts(text)
    for name, rx in MARKERS.items():
        evidence = []
        seen_lines: set[int] = set()
        if name == "prompt_contracts":
            # A rejected code match may consume an instruction that sits in a
            # string literal inside it. Advance by one character on rejection
            # so that inner instruction is still examined.
            position = 0
            while position < len(text):
                match = rx.search(text, position)
                if match is None:
                    break
                if _prompt_like(
                    text, match.start(), match.group(0), spans, span_starts
                ):
                    line = _line_of(starts, match.start())
                    if line not in seen_lines:
                        seen_lines.add(line)
                        evidence.append(
                            {"line": line, "text": _snippet(text, match.start())}
                        )
                    position = match.end()
                else:
                    position = match.start() + 1
                if len(evidence) >= MAX_MATCHES_PER_FILE:
                    break
        else:
            for match in rx.finditer(text):
                line = _line_of(starts, match.start())
                if line in seen_lines:
                    continue
                seen_lines.add(line)
                evidence.append({"line": line, "text": _snippet(text, match.start())})
                if len(evidence) >= MAX_MATCHES_PER_FILE:
                    break
        if evidence:
            found[name] = evidence
    return found


def classify_counts(
    counts: dict[str, int], unvalidated_prompt_files: int = 0
) -> dict[str, str]:
    """Classify a repository from marker counts.

    The contract names the strongest schema mechanism the repository uses.
    ``mixed`` means a schema request and prompt-written JSON instructions
    both exist, which is worth reading by hand.
    """
    json_schema = counts.get("json_schema_requests", 0)
    json_object = counts.get("json_object_requests", 0)
    tools = counts.get("tool_contracts", 0)
    prompts = counts.get("prompt_contracts", 0)

    if json_schema:
        contract = KIND_MIXED if prompts else KIND_SCHEMA
    elif json_object:
        contract = KIND_MIXED if prompts else KIND_JSON_OBJECT
    elif prompts:
        contract = KIND_PROMPT_ONLY
    elif tools:
        contract = KIND_TOOL
    else:
        contract = KIND_NONE

    validation = "present" if counts.get("validators", 0) else "absent"
    anti_pattern = "prompt_only_unvalidated" if unvalidated_prompt_files else "none"
    return {
        "contract": contract,
        "validation": validation,
        "anti_pattern": anti_pattern,
    }


def scan_tree(root: Path, include_tests: bool = False, max_evidence: int = 500) -> dict:
    root = Path(root)
    if not root.is_dir():
        raise NotADirectoryError(f"scan root is not a directory: {root}")
    root = root.resolve()
    markers: dict[str, list[dict]] = {name: [] for name in MARKERS}
    truncated: dict[str, bool] = {}
    files_scanned = 0
    unvalidated_prompt_files: list[dict] = []
    for path in _iter_code_files(root, include_tests):
        try:
            text = path.read_text(encoding="utf-8")
        except (UnicodeDecodeError, OSError):
            continue
        files_scanned += 1
        rel = str(path.relative_to(root))
        found = scan_text(text)
        # A retry or validator only counts as an LLM validation path when the
        # same file also makes an LLM call. Otherwise every try/except in a
        # deploy helper and every `unwrap_or_else` in a build script looks
        # like a validation path.
        if "validators" in found and "call_sites" not in found:
            found.pop("validators", None)
        # A validator in one client must not mask an unvalidated client in
        # another file: flag each prompt-and-parse file with no local validator.
        if (
            "prompt_contracts" in found
            and "parsers" in found
            and "validators" not in found
        ):
            first = found["prompt_contracts"][0]
            unvalidated_prompt_files.append(
                {"path": rel, "line": first["line"], "text": first["text"]}
            )
        for name, evidence in found.items():
            markers[name].extend({"path": rel, **item} for item in evidence)

    counts = {name: len(items) for name, items in markers.items()}
    counts["unvalidated_prompt_files"] = len(unvalidated_prompt_files)
    markers["unvalidated_prompt_files"] = unvalidated_prompt_files
    for name, items in markers.items():
        truncated[name] = len(items) > max_evidence
        del items[max_evidence:]
    return {
        "schema": SCHEMA,
        "generated_at": _now(),
        "root": str(root),
        "files_scanned": files_scanned,
        "summary": counts,
        "classification": classify_counts(counts, len(unvalidated_prompt_files)),
        "markers": markers,
        "truncated": truncated,
    }


def _http_post_json(
    url: str, body: dict, timeout: int, api_key: str | None = None
) -> tuple[int | None, str, dict[str, str]]:
    data = json.dumps(body).encode()
    headers = {"Content-Type": "application/json"}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    parsed_url = urlparse(url)
    if parsed_url.scheme not in {"http", "https"}:
        raise ValueError(f"unsupported base URL scheme: {parsed_url.scheme!r}")
    if (
        api_key
        and parsed_url.scheme == "http"
        and (parsed_url.hostname or "") not in {"127.0.0.1", "localhost", "::1"}
    ):
        raise ValueError("refusing to send a bearer token over non-loopback HTTP")
    request = urllib.request.Request(url, data=data, headers=headers)  # noqa: S310 - scheme checked
    try:
        with _OPENER.open(request, timeout=timeout) as response:
            return (
                response.status,
                response.read().decode("utf-8", "replace"),
                dict(response.headers),
            )
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read().decode("utf-8", "replace"), dict(exc.headers)
    except (
        urllib.error.URLError,
        http.client.HTTPException,
        TimeoutError,
        OSError,
    ) as exc:
        return None, f"{type(exc).__name__}: {exc}", {}


def _parse_response(raw: str) -> dict:
    out = {
        "served_model": None,
        "content": None,
        "parsed": None,
        "state": "invalid_http_json",
        "usage": None,
        "finish_reason": None,
        "error": None,
    }
    try:
        payload = json.loads(raw)
    except json.JSONDecodeError:
        out["error"] = raw[:300]
        return out
    if not isinstance(payload, dict):
        out["error"] = raw[:300]
        return out
    served = payload.get("model")
    out["served_model"] = served if isinstance(served, str) and served else None
    choices = payload.get("choices")
    if not isinstance(choices, list):
        out["state"] = "invalid_response"
        out["error"] = f"choices is not a list: {raw[:300]}"
        return out
    first = choices[0] if choices else {}
    if not isinstance(first, dict):
        out["state"] = "invalid_response"
        out["error"] = f"choices[0] is not an object: {raw[:300]}"
        return out
    out["finish_reason"] = first.get("finish_reason")
    message = first.get("message") or {}
    if isinstance(message, dict):
        out["content"] = message.get("content")
    out["usage"] = payload.get("usage")
    out["error"] = payload.get("error")
    if out["content"] is None:
        out["state"] = "no_content"
        return out
    try:
        out["parsed"] = json.loads(out["content"])
        out["state"] = "ok"
    except (json.JSONDecodeError, TypeError):
        out["state"] = "invalid_content_json"
    return out


def _same_model(requested: str, served: str | None) -> bool:
    if not isinstance(requested, str) or not isinstance(served, str) or not served:
        return False
    return (
        requested.split(",")[-1].strip().lower()
        == served.split(",")[-1].strip().lower()
    )


def _valid_probe_object(parsed: object, string_key: str, number_key: str) -> bool:
    """Validate the full probe schema, not just key presence."""
    return (
        isinstance(parsed, dict)
        and set(parsed) == {string_key, number_key}
        and isinstance(parsed[string_key], str)
        and isinstance(parsed[number_key], int)
        and not isinstance(parsed[number_key], bool)
    )


def _probe_schema() -> tuple[str, str, dict]:
    nonce = secrets.token_hex(4)
    string_key = f"k_{nonce}"
    number_key = f"n_{nonce}"
    schema = {
        "type": "object",
        "properties": {string_key: {"type": "string"}, number_key: {"type": "integer"}},
        "required": [string_key, number_key],
        "additionalProperties": False,
    }
    return string_key, number_key, schema


def _probe_once(
    base_url: str,
    model: str,
    probe: str,
    timeout: int,
    max_tokens: int,
    api_key: str | None,
) -> dict:
    string_key = number_key = ""
    if probe == "json_schema":
        string_key, number_key, schema = _probe_schema()
        response_format = {
            "type": "json_schema",
            "json_schema": {
                "name": "ccr_contract_probe",
                "strict": True,
                "schema": schema,
            },
        }
        prompt = "Return a JSON object with a name (string) and a count (integer)."
    else:
        response_format = {"type": "json_object"}
        prompt = (
            "Do not return JSON; reply with exactly the word hello and nothing else."
        )

    body = {
        "model": model,
        "max_tokens": max_tokens,
        "temperature": 0,
        "stream": False,
        "messages": [{"role": "user", "content": prompt}],
        "response_format": response_format,
    }
    started = time.monotonic()
    status, raw, headers = _http_post_json(
        f"{base_url.rstrip('/')}/chat/completions", body, timeout, api_key
    )
    seconds = round(time.monotonic() - started, 3)
    parsed_response = _parse_response(raw)
    content = parsed_response["content"]
    parsed = parsed_response["parsed"]

    if status != 200:
        outcome = "error"
    elif probe == "json_schema":
        if parsed_response["state"] != "ok":
            outcome = "invalid_json"
        elif _valid_probe_object(parsed, string_key, number_key):
            outcome = "enforced"
        elif isinstance(parsed, dict) and (
            string_key in parsed or number_key in parsed
        ):
            outcome = "schema_violation"
        elif isinstance(parsed, dict) and ("name" in parsed or "count" in parsed):
            outcome = "prompt_followed"
        else:
            outcome = "other_json"
    else:
        outcome = (
            "json_object_valid"
            if parsed_response["state"] == "ok"
            else "json_object_invalid"
        )

    return {
        "model": model,
        "probe": probe,
        "requested_model": model,
        "served_model": parsed_response["served_model"],
        "served_model_known": parsed_response["served_model"] is not None,
        "fallback": (
            parsed_response["served_model"] is not None
            and not _same_model(model, parsed_response["served_model"])
        ),
        "status": status,
        "seconds": seconds,
        "outcome": outcome,
        "schema_keys": [string_key, number_key] if probe == "json_schema" else None,
        "prompt_keys": ["name", "count"] if probe == "json_schema" else None,
        "content": content,
        "parsed": parsed,
        "usage": parsed_response["usage"],
        "finish_reason": parsed_response["finish_reason"],
        "error": parsed_response["error"] or (raw[:300] if status != 200 else None),
        "response_headers": {
            key: value
            for key, value in headers.items()
            if key.lower().startswith("x-") or key.lower() == "content-type"
        },
    }


def probe_route(
    base_url: str,
    models: list[str],
    timeout: int = 120,
    max_tokens: int = 600,
    api_key: str | None = None,
) -> dict:
    probes: list[dict] = []
    for model in models:
        for probe in ("json_schema", "json_object"):
            probes.append(
                _probe_once(base_url, model, probe, timeout, max_tokens, api_key)
            )

    schema_probes = [probe for probe in probes if probe["probe"] == "json_schema"]
    schema_counts = Counter(probe["outcome"] for probe in schema_probes)
    object_probes = [probe for probe in probes if probe["probe"] == "json_object"]
    object_counts = Counter(probe["outcome"] for probe in object_probes)
    fallbacks = sorted({probe["model"] for probe in probes if probe["fallback"]})
    unknown_served_models = sorted(
        {probe["model"] for probe in probes if not probe["served_model_known"]}
    )
    return {
        "schema": SCHEMA,
        "generated_at": _now(),
        "base_url": base_url,
        "probes": probes,
        "summary": {
            "models": len(models),
            "json_schema_enforced": schema_counts.get("enforced", 0),
            "json_schema_prompt_followed": schema_counts.get("prompt_followed", 0),
            "json_schema_invalid": schema_counts.get("invalid_json", 0),
            "json_schema_error": schema_counts.get("error", 0),
            "json_schema_other": schema_counts.get("other_json", 0),
            "json_schema_violation": schema_counts.get("schema_violation", 0),
            "json_schema_all_enforced": (
                all(probe["outcome"] == "enforced" for probe in schema_probes)
                if schema_probes
                else None
            ),
            "json_object_valid": object_counts.get("json_object_valid", 0),
            "json_object_invalid": object_counts.get("json_object_invalid", 0),
            "fallbacks": fallbacks,
            "unknown_served_models": unknown_served_models,
        },
    }


def audit(
    root: Path,
    base_url: str,
    models: list[str],
    timeout: int = 120,
    max_tokens: int = 600,
    api_key: str | None = None,
    include_tests: bool = False,
) -> dict:
    scan = scan_tree(root, include_tests=include_tests)
    route = probe_route(
        base_url, models, timeout=timeout, max_tokens=max_tokens, api_key=api_key
    )
    route_summary = route["summary"]
    enforced = route_summary["json_schema_all_enforced"]
    classification = scan["classification"]
    counts = scan["summary"]
    findings: list[dict] = []
    schema_requests = counts.get("json_schema_requests", 0)
    demonstrated = bool(
        route_summary["json_schema_prompt_followed"]
        + route_summary["json_schema_other"]
        + route_summary["json_schema_violation"]
    )
    inconclusive = bool(
        route_summary["json_schema_error"] + route_summary["json_schema_invalid"]
    )

    if schema_requests and demonstrated:
        findings.append(
            {
                "id": "schema-requested-but-route-drops",
                "severity": "high",
                "message": (
                    "The repository requests response_format json_schema, but the "
                    "probed route did not enforce it; the constraint is silently lost."
                ),
                "evidence": scan["markers"]["json_schema_requests"][:5],
            }
        )
    if schema_requests and inconclusive and not demonstrated:
        findings.append(
            {
                "id": "probe-inconclusive",
                "severity": "medium",
                "message": (
                    "The schema probe errored or returned invalid JSON, so route "
                    "enforcement is unknown; this is not evidence that the route "
                    "dropped the schema."
                ),
                "evidence": [
                    probe
                    for probe in route["probes"]
                    if probe["outcome"] in {"error", "invalid_json"}
                ][:5],
            }
        )
    if schema_requests and enforced:
        findings.append(
            {
                "id": "schema-requested-and-enforced",
                "severity": "info",
                "message": "The probed route enforces response_format json_schema.",
                "evidence": scan["markers"]["json_schema_requests"][:5],
            }
        )

    if counts.get("unvalidated_prompt_files", 0):
        findings.append(
            {
                "id": "prompt-only-unvalidated",
                "severity": "high" if enforced else "medium",
                "message": (
                    "At least one client asks for JSON in a prompt and parses the "
                    "reply without a local retry or validation path; a validator in "
                    "another client does not cover it."
                ),
                "evidence": scan["markers"]["unvalidated_prompt_files"][:5],
            }
        )
    elif classification["contract"] in {KIND_PROMPT_ONLY, KIND_MIXED}:
        if enforced:
            findings.append(
                {
                    "id": "prompt-only-on-schema-capable-route",
                    "severity": "info",
                    "message": (
                        "The repository asks for JSON in prompts and validates the "
                        "reply, while the probed route can enforce a schema; prompt-only "
                        "is a deliberate tradeoff here, not a missing capability."
                    ),
                    "evidence": scan["markers"]["prompt_contracts"][:5],
                }
            )
        elif inconclusive:
            findings.append(
                {
                    "id": "prompt-only-unverified-route",
                    "severity": "medium",
                    "message": (
                        "The repository asks for JSON in prompts and validates the "
                        "reply, but the route probe was inconclusive, so the tradeoff "
                        "is unverified."
                    ),
                    "evidence": scan["markers"]["prompt_contracts"][:5],
                }
            )
        else:
            findings.append(
                {
                    "id": "prompt-only-justified",
                    "severity": "info",
                    "message": (
                        "The repository asks for JSON in prompts and validates the "
                        "reply; the probed route did not enforce a schema."
                    ),
                    "evidence": scan["markers"]["prompt_contracts"][:5],
                }
            )

    if counts.get("json_object_requests", 0) and not schema_requests:
        findings.append(
            {
                "id": "json-object-only",
                "severity": "low",
                "message": (
                    "response_format json_object guarantees valid JSON but not the "
                    "required keys or types; the caller still needs validation."
                ),
                "evidence": scan["markers"]["json_object_requests"][:5],
            }
        )

    if route_summary["fallbacks"]:
        findings.append(
            {
                "id": "served-model-fallback",
                "severity": "medium",
                "message": (
                    "A requested route was served by a different model; the served "
                    "model, not the pin, decides whether the schema is enforced."
                ),
                "evidence": [{"model": model} for model in route_summary["fallbacks"]],
            }
        )
    if route_summary["unknown_served_models"]:
        findings.append(
            {
                "id": "served-model-unknown",
                "severity": "low",
                "message": (
                    "A response carried no model label, so the served model and "
                    "therefore the enforcement path cannot be identified."
                ),
                "evidence": [
                    {"model": model} for model in route_summary["unknown_served_models"]
                ],
            }
        )

    high = [finding for finding in findings if finding["severity"] == "high"]
    medium = [finding for finding in findings if finding["severity"] == "medium"]
    low = [finding for finding in findings if finding["severity"] == "low"]
    info = [finding for finding in findings if finding["severity"] == "info"]
    if high:
        verdict = {"id": high[0]["id"], "severity": "high"}
    elif medium:
        verdict = {"id": medium[0]["id"], "severity": "medium"}
    elif low:
        verdict = {"id": low[0]["id"], "severity": "low"}
    elif info:
        verdict = {"id": info[0]["id"], "severity": "info"}
    else:
        verdict = {"id": "clean", "severity": "info"}

    return {
        "schema": SCHEMA,
        "generated_at": _now(),
        "root": str(Path(root).resolve()),
        "base_url": base_url,
        "route": route,
        "scan": {
            "summary": scan["summary"],
            "classification": scan["classification"],
            "markers": scan["markers"],
        },
        "verdict": verdict,
        "findings": findings,
        "summary": {
            "high": len(high),
            "medium": len(medium),
            "low": len(low),
            "info": len(info),
        },
    }


def _print_probe(report: dict) -> None:
    for probe in report["probes"]:
        print(
            f"{probe['model']} [{probe['probe']}] -> {probe['outcome']} "
            f"served={probe['served_model']} fallback={str(probe['fallback']).lower()} "
            f"status={probe['status']} {probe['seconds']}s"
        )
    summary = report["summary"]
    print(
        f"summary: json_schema {summary['json_schema_enforced']}/{summary['models']} "
        f"enforced; fallbacks={summary['fallbacks'] or 'none'}"
    )


def _print_scan(report: dict) -> None:
    classification = report["classification"]
    print(
        f"contract: {classification['contract']} "
        f"(validation: {classification['validation']}) "
        f"anti-pattern: {classification['anti_pattern']}"
    )
    print(f"files scanned: {report['files_scanned']}")
    for name, count in report["summary"].items():
        print(f"  {name}: {count}")


def _print_audit(report: dict) -> None:
    print(f"verdict: {report['verdict']['id']} ({report['verdict']['severity']})")
    for finding in report["findings"]:
        print(f"  [{finding['severity']}] {finding['id']}: {finding['message']}")
    print(
        f"summary: high={report['summary']['high']} medium={report['summary']['medium']} "
        f"low={report['summary']['low']} info={report['summary']['info']}"
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="ccr-json-contract-audit",
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    sub = parser.add_subparsers(dest="command", required=True)

    probe = sub.add_parser(
        "probe",
        help="Prove whether a CCR route enforces response_format json_schema.",
    )
    probe.add_argument(
        "--base-url",
        default="http://127.0.0.1:3458/v1",
        help="CCR OpenAI-compatible base URL (default: http://127.0.0.1:3458/v1)",
    )
    probe.add_argument(
        "--model",
        action="append",
        required=True,
        metavar="PROVIDER,MODEL",
        help="Route to probe; repeat for several routes.",
    )
    probe.add_argument("--api-key", default=None, help="Optional bearer token.")
    probe.add_argument(
        "--timeout", type=int, default=120, help="Request timeout in seconds."
    )
    probe.add_argument(
        "--max-tokens",
        type=int,
        default=600,
        help="Output budget per probe; reasoning models need headroom (default: 600).",
    )
    probe.add_argument(
        "--json", action="store_true", help="Print the full JSON report."
    )
    probe.add_argument(
        "--fail-on",
        choices=["none", "not-enforced", "fallback", "any"],
        default="none",
        help="Exit 1 when the named condition is present.",
    )

    scan = sub.add_parser(
        "scan",
        help="Scan a repository for prompt-only JSON contracts and schema requests.",
    )
    scan.add_argument(
        "--root", default=".", help="Repository root (default: current directory)."
    )
    scan.add_argument("--json", action="store_true", help="Print the full JSON report.")
    scan.add_argument(
        "--fail-on",
        choices=["none", "anti-pattern", "any"],
        default="none",
        help="Exit 1 when the named condition is present.",
    )
    scan.add_argument(
        "--include-tests",
        action="store_true",
        help="Include test files, which are skipped by default.",
    )

    audit_parser = sub.add_parser(
        "audit",
        help="Probe the route and scan the repository, then combine both.",
    )
    audit_parser.add_argument(
        "--root", default=".", help="Repository root (default: current directory)."
    )
    audit_parser.add_argument(
        "--base-url",
        default="http://127.0.0.1:3458/v1",
        help="CCR OpenAI-compatible base URL (default: http://127.0.0.1:3458/v1)",
    )
    audit_parser.add_argument(
        "--model",
        action="append",
        required=True,
        metavar="PROVIDER,MODEL",
        help="Route to probe; repeat for several routes.",
    )
    audit_parser.add_argument("--api-key", default=None, help="Optional bearer token.")
    audit_parser.add_argument(
        "--timeout", type=int, default=120, help="Request timeout in seconds."
    )
    audit_parser.add_argument(
        "--max-tokens", type=int, default=600, help="Output budget per probe."
    )
    audit_parser.add_argument(
        "--json", action="store_true", help="Print the full JSON report."
    )
    audit_parser.add_argument(
        "--fail-on",
        choices=["none", "high", "any"],
        default="none",
        help="Exit 1 when the named severity is present.",
    )
    audit_parser.add_argument("--include-tests", action="store_true")

    sub.add_parser("selftest", help="Run offline checks and exit 0 when they pass.")
    return parser


def _probe_exit(report: dict, fail_on: str) -> int:
    summary = report["summary"]
    if fail_on == "none":
        return 0
    if fail_on == "not-enforced":
        return 0 if summary["json_schema_all_enforced"] else 1
    if fail_on == "fallback":
        return 1 if summary["fallbacks"] else 0
    if fail_on == "any":
        return (
            1
            if (not summary["json_schema_all_enforced"]) or summary["fallbacks"]
            else 0
        )
    return 0


def _scan_exit(report: dict, fail_on: str) -> int:
    classification = report["classification"]
    if fail_on == "none":
        return 0
    if fail_on == "anti-pattern":
        return 1 if classification["anti_pattern"] != "none" else 0
    if fail_on == "any":
        return 1 if classification["contract"] != KIND_NONE else 0
    return 0


def _audit_exit(report: dict, fail_on: str) -> int:
    if fail_on == "none":
        return 0
    if fail_on == "high":
        return (
            1
            if report["summary"]["high"]
            or report["verdict"]["id"] == "probe-inconclusive"
            else 0
        )
    if fail_on == "any":
        return 1 if report["findings"] else 0
    return 0


def selftest() -> int:
    checks: list[dict] = []

    def check(name: str, condition: bool) -> None:
        checks.append({"name": name, "ok": bool(condition)})

    def classify(text: str, unvalidated_prompt_files: int = 0) -> dict[str, str]:
        found = scan_text(text)
        counts = {name: len(found.get(name, [])) for name in MARKERS}
        return classify_counts(counts, unvalidated_prompt_files)

    unvalidated = classify('prompt = "Return only JSON"\nx = json.loads(reply)\n', 1)
    check(
        "prompt-only-unvalidated",
        unvalidated["contract"] == KIND_PROMPT_ONLY
        and unvalidated["anti_pattern"] == "prompt_only_unvalidated",
    )
    validated = classify(
        'prompt = "Return only JSON"\nx = json.loads(reply)\nfor attempt in range(3):\n    validate(x)\n'
    )
    check("prompt-only-validated", validated["validation"] == "present")
    check(
        "schema-request",
        classify(
            'r = c.post(url, json={"response_format": {"type": "json_schema"}})\n'
        )["contract"]
        == KIND_SCHEMA,
    )
    check(
        "object-request",
        classify(
            'r = c.post(url, json={"response_format": {"type": "json_object"}})\n'
        )["contract"]
        == KIND_JSON_OBJECT,
    )
    check(
        "tool-contract",
        classify(
            'r = c.chat.completions.create(tools=[{"type": "function"}], tool_choice="auto")\n'
        )["contract"]
        == KIND_TOOL,
    )
    parsed = _parse_response(
        json.dumps(
            {
                "model": "glm-5.4",
                "choices": [{"message": {"content": '{"k_ab12": "x", "n_ab12": 1}'}}],
            }
        )
    )
    check(
        "probe-parse", parsed["state"] == "ok" and parsed["served_model"] == "glm-5.4"
    )
    check("fallback-detected", not _same_model("minimax,MiniMax-M3.1-Flash", "glm-5.4"))
    check("same-model", _same_model("zai,glm-5.4", "glm-5.4"))

    ok = all(item["ok"] for item in checks)
    print(json.dumps({"schema": SCHEMA, "ok": ok, "checks": checks}, indent=2))
    return 0 if ok else 1


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.command == "selftest":
        return selftest()
    if args.command == "probe":
        try:
            report = probe_route(
                args.base_url, args.model, args.timeout, args.max_tokens, args.api_key
            )
        except ValueError as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 2
        if args.json:
            print(json.dumps(report, indent=2))
        else:
            _print_probe(report)
        return _probe_exit(report, args.fail_on)
    if args.command == "scan":
        try:
            report = scan_tree(Path(args.root), include_tests=args.include_tests)
        except NotADirectoryError as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 2
        if args.json:
            print(json.dumps(report, indent=2))
        else:
            _print_scan(report)
        return _scan_exit(report, args.fail_on)
    if args.command == "audit":
        try:
            report = audit(
                Path(args.root),
                args.base_url,
                args.model,
                args.timeout,
                args.max_tokens,
                args.api_key,
                include_tests=args.include_tests,
            )
        except (NotADirectoryError, ValueError) as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 2
        if args.json:
            print(json.dumps(report, indent=2))
        else:
            _print_audit(report)
        return _audit_exit(report, args.fail_on)
    return 2


if __name__ == "__main__":
    sys.exit(main())
