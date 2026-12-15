#!/usr/bin/env bash
# Count per-hour served-tier successes across every CCR listener log family.
# Scans both the legacy stdout logs and the live stderr logs, strips ANSI SGR
# escapes before matching, and writes hour, tier, and lane rows. Bash 3.2 safe.
set -euo pipefail

LOGDIR="${CCR_SERVED_COUNTS_LOGDIR:-/Users/kearm/.claude-code-router/logs}"
OUTDIR=/Users/kearm/ccr-rust/build/reports/ccr-served-counts
DAYS=0
STDOUT_ONLY=0

usage() {
  printf 'usage: %s [--days N] [--out PATH] [--stdout]\n' "${0##*/}" >&2
  printf 'with --stdout, print TSV rows to stdout and do not create report files\n' >&2
  printf 'example: %s --days 2\n' "${0##*/}" >&2
  printf 'anti-pattern: hand-rolling an awk parser over colored CCR stderr, or scanning only the stdout logs that stopped on 2026-11-26.\n' >&2
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --days) DAYS="$2"; shift 2 ;;
    --days=*) DAYS="${1#*=}"; shift ;;
    --out) OUTDIR="$2"; shift 2 ;;
    --out=*) OUTDIR="${1#*=}"; shift ;;
    --stdout) STDOUT_ONLY=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage; exit 2 ;;
  esac
done

case "$DAYS" in ''|*[!0-9]*) usage; exit 2 ;; esac
if [ "$STDOUT_ONLY" -eq 1 ]; then
  OUT=""
else
  mkdir -p "$OUTDIR"
  OUT="$OUTDIR/ccr_served_counts.tsv"
  : > "$OUT"
fi

if [ "$DAYS" -gt 0 ]; then
  CUTOFF="$(date -u -v-"$DAYS"d '+%Y-%m-%dT%H' 2>/dev/null || true)"
else
  CUTOFF=""
fi

scan_file() {
  local file="$1" lane="$2"
  [ -f "$file" ] || return 0
  # shellcheck disable=SC2016
  sed -e 's/\x1b\[[0-9;]*m//g' "$file" | awk -v lane="$lane" -v cutoff="$CUTOFF" '
    /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T[0-9][0-9]/ {
      hour = substr($0, 1, 13)
      if (cutoff != "" && hour < cutoff) { hour = "" }
    }
    /Success on / {
      if (hour != "") { print_success(hour, lane) }
    }
    /Streaming started on / {
      if (hour != "") { print_success(hour, lane) }
    }
    function print_success(hour, lane) {
      if (match($0, /(Success on|Streaming started on) [A-Za-z0-9_.-]+/)) {
        tier = substr($0, RSTART, RLENGTH)
        sub(/.* on /, "", tier)
        sub(/,.*/, "", tier)
        print hour "\t" tier "\t" lane
      }
    }'
}

scan_all() {
  scan_file "$LOGDIR/service.stdout.log" main
  scan_file "$LOGDIR/service.stderr.log" main
  scan_file "$LOGDIR/workers.stdout.log" worker
  scan_file "$LOGDIR/workers.stderr.log" worker
  scan_file "$LOGDIR/reviewers.stdout.log" reviewers
  scan_file "$LOGDIR/reviewers.stderr.log" reviewers
  scan_file "$LOGDIR/auth-service.stdout.log" auth
  scan_file "$LOGDIR/auth-service.stderr.log" auth
}

if [ "$STDOUT_ONLY" -eq 1 ]; then
  scan_all
else
  scan_all >> "$OUT"
fi

if [ "$STDOUT_ONLY" -eq 0 ]; then
  printf 'wrote %s rows to %s\n' "$(wc -l < "$OUT" | tr -d ' ')" "$OUT" >&2
fi
