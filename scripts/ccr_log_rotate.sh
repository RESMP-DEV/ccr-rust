#!/usr/bin/env bash
# Rotate a log with copy-truncate semantics so a live service keeps its fd.
# Keeps a bounded number of compressed generations and never deletes the
# active file. Bash 3.2 safe.
set -euo pipefail

DRY_RUN=0
# 50 MiB matches the harness-canary `max_log_bytes` bound for com.kearm.* and
# dev.resmp.* launchd services, so rotation happens before the canary warns.
THRESHOLD_MB=50
KEEP=5

usage() {
  printf 'usage: %s [--dry-run] [--threshold-mb N] [--keep N] FILE...\n' "${0##*/}" >&2
  printf 'example: %s --dry-run ~/.claude-code-router/logs/*.log\n' "${0##*/}" >&2
  printf 'anti-pattern: deleting a log a live service still holds open, or letting it grow unbounded.\n' >&2
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --dry-run) DRY_RUN=1; shift ;;
    --threshold-mb) THRESHOLD_MB="$2"; shift 2 ;;
    --threshold-mb=*) THRESHOLD_MB="${1#*=}"; shift ;;
    --keep) KEEP="$2"; shift 2 ;;
    --keep=*) KEEP="${1#*=}"; shift ;;
    -h|--help) usage; exit 0 ;;
    --) shift; break ;;
    -*) usage; exit 2 ;;
    *) break ;;
  esac
done

[ "$#" -ge 1 ] || { usage; exit 2; }
case "$THRESHOLD_MB" in ''|*[!0-9]*) usage; exit 2 ;; esac
case "$KEEP" in ''|*[!0-9]*) usage; exit 2 ;; esac

if command -v zstd >/dev/null 2>&1; then
  # --rm removes the uncompressed copy; gzip removes its source by default.
  COMPRESS="zstd -q -f -T0 --rm"
  EXT="zst"
elif command -v gzip >/dev/null 2>&1; then
  COMPRESS="gzip -f"
  EXT="gz"
else
  printf 'no zstd or gzip on PATH\n' >&2
  exit 3
fi

rotate_one() {
  local file="$1" size_mb i
  [ -f "$file" ] || { printf 'skip %s: not a regular file\n' "$file"; return 0; }
  size_mb="$(du -m "$file" | awk '{print $1}')"
  if [ "${size_mb:-0}" -lt "$THRESHOLD_MB" ]; then
    printf 'keep %s: %sMB below %sMB\n' "$file" "$size_mb" "$THRESHOLD_MB"
    return 0
  fi
  if [ "$DRY_RUN" -eq 1 ]; then
    printf 'would rotate %s: %sMB at threshold %sMB keep %s\n' "$file" "$size_mb" "$THRESHOLD_MB" "$KEEP"
    return 0
  fi
  i=$((KEEP - 1))
  while [ "$i" -ge 1 ]; do
    if [ -f "$file.$i.$EXT" ]; then
      mv -f "$file.$i.$EXT" "$file.$((i + 1)).$EXT"
    fi
    i=$((i - 1))
  done
  cp -p "$file" "$file.rotating"
  $COMPRESS "$file.rotating"
  mv -f "$file.rotating.$EXT" "$file.1.$EXT"
  : > "$file"
  printf 'rotated %s: %sMB kept %s generations (%s)\n' "$file" "$size_mb" "$KEEP" "$EXT"
}

for target in "$@"; do
  rotate_one "$target"
done
