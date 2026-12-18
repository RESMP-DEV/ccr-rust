#!/usr/bin/env python3
"""Keep Codex metadata aligned with the governed CCR route aliases."""

from __future__ import annotations

import argparse
import copy
import json
import os
import re
import sys
import tempfile
from pathlib import Path
from typing import Any

DEFAULT_CATALOG = Path.home() / ".codex" / "ccr-live-model-catalog.json"
# The metadata donor for every generated CCR entry. It is the model CCR serves
# as its canonical Z.AI coding-plan primary, and 2026-11-23 moved it from
# glm-5.3 to glm-5.4. The donor itself must exist in the live catalog with its
# own real capability fields: the builder never synthesizes a missing glm-5.4
# profile by cloning an older model such as glm-5.3, so a live catalog without
# glm-5.4 fails the sync with a structured error. Other CCR route slugs clone
# the glm-5.4 donor's Codex harness profile because CCR translates Responses
# calls across tiers, except where SLUG_CAPABILITY_OVERRIDES supplies a
# route-specific measured override (such as Strata's 1M native window and
# tool surface).
SOURCE_SLUG = "glm-5.4"
GLM_REASONING_EFFORTS = ("low", "high", "max")
BASE_INSTRUCTIONS_OPERATIONAL_RULES = (
    "Event-driven waiting: when results are pending from an external system, "
    "use blocking or event-driven wait commands (`gh-pr-wait`, `summon wait`, "
    "`gh event listen`) and continue when the completion event arrives instead "
    "of writing sleep-and-status loops. "
    "Parallel batching: issue independent tool calls together in one parallel "
    "batch, while keeping dependent or explicitly ordered calls sequential. "
    "Anti-redundancy and no-spiral rules: do not repeat a tool call, command, "
    "completed-step preamble, or check whose evidence is already available. If "
    "the same approach fails or yields no new evidence, stop repeating it, "
    "inspect the primary artifact, and report the exact blocker or choose a "
    "materially different path."
)
BASE_INSTRUCTIONS_RULES_MARKER = "Anti-redundancy and no-spiral rules:"
# Polling guidance is the anti-pattern this scrub removes. The marker list is
# wider than the word "poll" on purpose: a sleep-and-status loop, a re-check
# loop and "check again" phrasing are the same anti-pattern in other shapes,
# and a scrub that only recognises one of them leaves the catalog in a state
# the next pass cannot tell apart from a clean one.
_POLLING_MARKER = re.compile(
    r"\b(?:poll\w*|sleep\s+\d[\d.]*s?|re-?check\w*|check\s+again|"
    r"keep\s+checking|repeatedly\s+(?:check|poll\w*)|retry\s+in\s+a\s+loop)\b",
    re.IGNORECASE,
)
# A prohibition of polling is guidance worth keeping, not the anti-pattern.
_POLLING_NEGATION = re.compile(
    r"\b(?:do\s+not|don't|never|avoid|without)\b[^.!?;,\n]{0,40}"
    r"\b(?:poll\w*|sleep\s+\d[\d.]*s?|re-?check\w*|check\s+again)\b",
    re.IGNORECASE,
)
# The managed rules block names the anti-pattern in order to forbid it, so the
# sentence that does so survives the scrub that removes the anti-pattern.
_PROTECTED_PHRASES = re.compile(r"sleep-and-status|anti-pattern", re.IGNORECASE)
_PARAGRAPH_SPLIT = re.compile(r"(\n[ \t]*\n)")
# A clause runs to a semicolon, an exclamation or a question mark, or to a
# full stop that ends a sentence. A full stop inside a word is part of the
# clause, so a version number or a file name survives the scrub. The end of
# the text ends a clause too, so a trailing clause without punctuation is not
# lost.
_CLAUSE_PATTERN = re.compile(r"([^;!?\n]*?)([;!?]+|\.(?=\s|$)|$)([ \t\n]*)")


def served_targets(policy: dict[str, Any] | None = None) -> dict[str, dict[str, str]]:
    """Derive catalog targets from the governed policy so routes cannot drift.

    A hardcoded target list silently rots: the 2026-11-23 cutover moved every
    governed consumer to GLM-5.4 while the list still advertised retired
    Qwen and DeepSeek checkpoints. Reading the policy makes a new route fail
    the sync loudly instead of leaving a stale catalog behind.
    """
    if policy is None:
        import ccr_fallback_policy

        policy = ccr_fallback_policy.load_policy()
    routes = set(policy.get("routes", []))
    for consumer in policy.get("consumers", {}).values():
        primary = consumer.get("primary")
        if primary:
            routes.add(primary)
        routes.update(consumer.get("additional_routes", []))
        routes.update(consumer.get("direct_routes", []))
    targets: dict[str, dict[str, str]] = {}
    for route in sorted(routes):
        provider, _, model = route.partition(",")
        display_name, description = target_metadata(provider, model)
        targets[route] = {"display_name": display_name, "description": description}
        targets.setdefault(
            model,
            {
                "display_name": display_name,
                "description": description,
            },
        )
    targets.setdefault(
        "ccr-primary",
        {
            "display_name": "CCR Primary (GLM 5.4)",
            "description": (
                "Stable CCR primary alias; metadata mirrors the current GLM 5.4 "
                "primary tier."
            ),
        },
    )
    return targets


def target_metadata(provider: str, model: str) -> tuple[str, str]:
    """Return the display name and provenance for one served model."""
    if model == "glm-5.4":
        return (
            "GLM 5.4 (Z.ai via CCR)",
            "GLM 5.4 via CCR. Z.AI declares 1M context, 128K max output, "
            "and text/image/video/file input with text output; see "
            "docs.z.ai/guides/llm/glm-5.4.",
        )
    if model == "qwen4-35b-a3b-strata":
        return (
            "Qwen4-35B-A3B Strata (B550 via CCR)",
            "Qwen4-35B-A3B served by the Strata router on B550 through CCR. The "
            "server advertises the model's native 1048576-token context and "
            "rejects an oversized prompt instead of truncating it, so this "
            "entry declares 1048576 tokens of context, a 99 percent usable "
            "margin, and no Codex freeform patch tool.",
        )
    return (
        f"{model} (via CCR)",
        f"{model} through the exact {provider} CCR route; metadata mirrors GLM 5.4.",
    )


# Measured capability overrides for slugs whose served model has a profile of
# its own. The donor clone above would otherwise publish a 1M-token context
# window with no usable margin, a freeform patch tool, and Codex-only
# experimental tools, and a client that trusts those fields would build a
# prompt the upstream rejects. Each override replaces exactly the fields that
# were measured on the served model.
SLUG_CAPABILITY_OVERRIDES: dict[str, dict[str, Any]] = {
    slug: {
        # The Strata server advertises the model's native 1,048,576-token
        # context (max_position_embeddings 1048576, rope_scaling null) and
        # never truncates a request that does not fit.
        "context_window": 1048576,
        # 99 percent leaves 10,486 tokens of headroom, which covers the 4,096
        # output reserve the route pins.
        "effective_context_window_percent": 99,
        # Make the donor value explicit so the pair is self-consistent.
        "max_context_window": 1048576,
        # The Strata server exposes no Codex freeform patch tool.
        "apply_patch_tool_type": None,
        # No multi-agent surface is advertised by the Strata server.
        "multi_agent_version": None,
        # No Codex-only experimental tools exist on this route.
        "experimental_supported_tools": [],
    }
    for slug in (
        "strata-b550,qwen4-35b-a3b-strata",
        "qwen4-35b-a3b-strata",
    )
} | {
    slug: {
        # MiniMax serves a 204,800-token context window on these routes;
        # cloning the glm-5.4 donor's 1M window makes clients build prompts
        # the upstream rejects with HTTP 400.
        "context_window": 204800,
    }
    for slug in (
        "minimax,MiniMax-M3.1-Flash",
        "MiniMax-M3.1-Flash",
        "minimax,MiniMax-M4",
        "MiniMax-M4",
    )
}


RETIRED_SLUGS = frozenset(
    {
        # 2026-11-23: GLM-5.4 supersedes GLM-5.3 and GLM-5.3 FlashX; GLM-5.3 Flash
        # was restored to the shared fallback policy on 2026-12-04, so only the
        # genuinely retired slugs remain here.
        "glm-5.3",
        "zai,glm-5.3",
        "glm-5.3-flashx",
        "zai,glm-5.3-flashx",
        "MiniMax-M3.1-Flash-Preview",
        "minimax,MiniMax-M3.1-Flash-Preview",
    }
)


def load_catalog(path: Path) -> dict[str, Any]:
    document = json.loads(path.read_text())
    if not isinstance(document, dict) or not isinstance(document.get("models"), list):
        raise TypeError("catalog must contain a models array")
    for entry in document["models"]:
        if not isinstance(entry, dict) or not isinstance(entry.get("slug"), str):
            raise TypeError("every catalog model entry must be an object with a slug")
    return document


def entry_by_slug(document: dict[str, Any], slug: str) -> dict[str, Any] | None:
    for entry in document["models"]:
        if entry.get("slug") == slug:
            return entry
    return None


def normalize_source_reasoning_metadata(source: dict[str, Any]) -> bool:
    """Pin the glm-5.4 source entry to GLM-5.4's provider-native effort labels."""
    before = copy.deepcopy(source)
    source["defaultReasoningEffort"] = "max"
    source["default_reasoning_effort"] = "max"
    source["default_reasoning_level"] = "max"
    source["supported_reasoning_efforts"] = list(GLM_REASONING_EFFORTS)
    source["supported_reasoning_levels"] = [
        {"effort": effort, "description": f"{effort} reasoning"}
        for effort in GLM_REASONING_EFFORTS
    ]
    return source != before


def _clauses(text: str) -> list[str]:
    """The clauses of a text, without their terminators."""
    return [
        content.strip()
        for content, _, _ in (
            (match.group(1), match.group(2), match.group(3))
            for match in _CLAUSE_PATTERN.finditer(text)
        )
        if content.strip()
    ]


def _scrub_paragraph(paragraph: str) -> str:
    """Remove the polling clauses of one paragraph and keep its layout.

    The paragraph is rebuilt clause by clause, so the blank lines, the hard
    line breaks and the spacing between the surviving clauses are the ones the
    catalog already had.
    """
    if not _POLLING_MARKER.search(paragraph):
        return paragraph
    kept: list[tuple[str, str, str]] = []
    for match in _CLAUSE_PATTERN.finditer(paragraph):
        content, terminator, spacing = match.group(1), match.group(2), match.group(3)
        stripped = content.strip()
        if not stripped:
            continue
        if _PROTECTED_PHRASES.search(stripped) and not _POLLING_MARKER.search(stripped):
            # A clause that names the anti-pattern in order to forbid it is
            # kept, and only that clause: the exemption does not extend to the
            # rest of the paragraph, and a clause that also carries a polling
            # directive is not exempt at all.
            kept.append((stripped, terminator, spacing))
            continue
        if _POLLING_MARKER.search(stripped) and not _POLLING_NEGATION.search(stripped):
            if terminator in ".!?" and kept and kept[-1][1] == ";":
                kept[-1] = (kept[-1][0], terminator, kept[-1][2])
            continue
        kept.append((stripped, terminator, spacing))
    return "".join(
        content + terminator + spacing for content, terminator, spacing in kept
    )


def _scrub_polling_guidance(text: str) -> str:
    """Remove polling guidance in any shape, in one pass.

    A paragraph without a marker is returned untouched, so a clean catalog
    keeps its exact layout, and a paragraph with one loses only the clauses
    that carry it, so one apply leaves nothing for a second pass to find.
    """
    if not _POLLING_MARKER.search(text):
        return text
    parts = _PARAGRAPH_SPLIT.split(text)
    rebuilt: list[str] = []
    for index, part in enumerate(parts):
        if index % 2 == 1:
            rebuilt.append(part)
            continue
        rebuilt.append(_scrub_paragraph(part))
    return "".join(rebuilt)


def polling_residue(instructions: str) -> list[str]:
    """Report polling guidance that survives the scrub.

    The check is content based on purpose: a catalog whose base instructions
    still carry the anti-pattern must not report a clean state just because
    the managed rules marker is present. A prohibition of polling is
    guidance, not the anti-pattern, so it is not residue.
    """
    body = instructions.replace(BASE_INSTRUCTIONS_OPERATIONAL_RULES, "")
    scrubbed = _scrub_polling_guidance(body)
    residue: set[str] = set()
    for clause in _clauses(scrubbed):
        # The negation belongs to the clause it is in, so a prohibition in an
        # earlier clause does not exempt a later directive.
        if _POLLING_NEGATION.search(clause):
            continue
        residue.update(match.group(0) for match in _POLLING_MARKER.finditer(clause))
    return sorted(residue)


def normalize_source_base_instructions(source: dict[str, Any]) -> bool:
    """Scrub polling guidance and pin the CCR operating discipline.

    The managed rules block is removed before the scrub and re-appended
    afterwards, so the block that names sleep-and-status loops as the
    anti-pattern survives the scrub that removes that anti-pattern.
    """
    before = copy.deepcopy(source)
    instructions = source.get("base_instructions")
    if not isinstance(instructions, str):
        instructions = ""
    body = instructions.replace(BASE_INSTRUCTIONS_OPERATIONAL_RULES, "")
    body = _scrub_polling_guidance(body).strip()
    source["base_instructions"] = (
        f"{body}\n\n{BASE_INSTRUCTIONS_OPERATIONAL_RULES}"
        if body
        else BASE_INSTRUCTIONS_OPERATIONAL_RULES
    )
    return source != before


def derive_entry(source: dict[str, Any], target: dict[str, str]) -> dict[str, Any]:
    derived = copy.deepcopy(source)
    slug = target["slug"]
    for field in ("id", "model", "slug"):
        derived[field] = slug
    for field in ("displayName", "display_name"):
        derived[field] = target["display_name"]
    derived["description"] = target["description"]
    override = SLUG_CAPABILITY_OVERRIDES.get(slug)
    if override is not None:
        derived.update(copy.deepcopy(override))
    return derived


def catalog_sync(
    path: Path = DEFAULT_CATALOG,
    *,
    apply: bool = False,
    snapshot_root: Path | None = None,
    take_snapshot: bool = True,
    policy: dict[str, Any] | None = None,
) -> dict[str, Any]:
    result: dict[str, Any] = {
        "catalog": str(path),
        "applied": apply,
        "changes": [],
        "errors": [],
    }
    try:
        document = load_catalog(path)
        source = entry_by_slug(document, SOURCE_SLUG)
        if source is None:
            raise ValueError(f"source model metadata is absent: {SOURCE_SLUG}")
        if not isinstance(source.get("context_window"), int):
            raise TypeError(
                f"source model metadata has invalid context_window: {SOURCE_SLUG}"
            )
        original_instructions = source.get("base_instructions")
        if not isinstance(original_instructions, str):
            original_instructions = ""
        reasoning_changed = normalize_source_reasoning_metadata(source)
        instructions_changed = normalize_source_base_instructions(source)
        if reasoning_changed or instructions_changed:
            result["changes"].append({"action": "normalize", "slug": SOURCE_SLUG})
        # The residue is measured on the instructions as they were, because
        # the scrub has already run by the time the check would look at them.
        residue = polling_residue(original_instructions)
        if residue:
            result["errors"].append(
                f"polling guidance survives the scrub in {SOURCE_SLUG}: {residue}"
            )

        models = [
            entry
            for entry in document["models"]
            if entry.get("slug") not in RETIRED_SLUGS
        ]
        removed = len(document["models"]) - len(models)
        if removed:
            result["changes"].append(
                {"action": "remove", "slugs": sorted(RETIRED_SLUGS)}
            )

        counts: dict[str, int] = {}
        for entry in models:
            slug = entry.get("slug")
            counts[slug] = counts.get(slug, 0) + 1
        for slug, count in sorted(counts.items(), key=lambda item: str(item[0])):
            if count > 1:
                result["errors"].append(f"duplicate catalog slug: {slug}")
        if result["errors"]:
            raise ValueError("; ".join(result["errors"]))

        targets = served_targets(policy)
        for slug, metadata in targets.items():
            target = {"slug": slug, **metadata}
            matches = [entry for entry in models if entry.get("slug") == slug]
            derived = derive_entry(source, target)
            current = matches[0] if matches else None
            action = "update" if current is not None else "add"
            if current != derived:
                result["changes"].append({"action": action, "slug": slug})
            models = [entry for entry in models if entry.get("slug") != slug]
            models.append(derived)

        target_slugs = set(targets)
        # Keep the donor even if a future policy drops its bare alias.
        target_slugs.add(SOURCE_SLUG)
        pruned = [entry for entry in models if entry.get("slug") in target_slugs]
        stale = len(models) - len(pruned)
        if stale:
            result["changes"].append({"action": "prune", "count": stale})
        models = pruned

        document["models"] = models
        if result["errors"]:
            raise ValueError("; ".join(result["errors"]))
    except (OSError, TypeError, ValueError, json.JSONDecodeError) as error:
        result["errors"].append(f"{type(error).__name__}: {error}")

    result["ok"] = not result["changes"] and not result["errors"]
    if not apply or result["errors"] or not result["changes"]:
        return result
    if take_snapshot:
        result["snapshot"] = take_pre_write_snapshot(snapshot_root)
    write_catalog(path, document)
    result["ok"] = True
    return result


def take_pre_write_snapshot(root: Path | None) -> dict[str, Any]:
    script_root = Path(__file__).resolve().parent
    if str(script_root) not in sys.path:
        sys.path.insert(0, str(script_root))
    import ccr_recovery

    return ccr_recovery.pre_snapshot(
        root or ccr_recovery.SNAPSHOT_ROOT, "pre-catalog-sync"
    )


def write_catalog(path: Path, document: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    mode = path.stat().st_mode & 0o777 if path.exists() else 0o600
    descriptor, temporary_name = tempfile.mkstemp(
        prefix=f".{path.name}.", dir=path.parent
    )
    try:
        with os.fdopen(descriptor, "w") as handle:
            json.dump(document, handle, indent=2, sort_keys=True)
            handle.write("\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(temporary_name, mode)
        os.replace(temporary_name, path)
    except BaseException:
        try:
            os.unlink(temporary_name)
        except FileNotFoundError:
            pass
        raise


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--catalog", type=Path, default=DEFAULT_CATALOG)
    parser.add_argument(
        "--check", action="store_true", help="Report drift without writing"
    )
    parser.add_argument("--snapshot-root", type=Path)
    parser.add_argument(
        "--no-snapshot",
        action="store_true",
        help="Skip the pre-write recovery snapshot (tests and emergency use only)",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    result = catalog_sync(
        args.catalog,
        apply=not args.check,
        snapshot_root=args.snapshot_root,
        take_snapshot=not args.no_snapshot,
    )
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0 if result["ok"] and not result["errors"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
