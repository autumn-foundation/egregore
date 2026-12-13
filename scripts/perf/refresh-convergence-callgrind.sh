#!/usr/bin/env bash
# Deterministic-counter harness for repeated no-change `eg refresh` (Ledger,
# issue #553).
#
# A refresh of an unchanged working tree should converge to a no-op, as the
# issue #130 contract promises for re-ingest. This harness measures what a
# repeated no-change refresh actually writes and what it costs later reads:
#
#   1. scans the repository and ingests the graph into a FRESH store;
#   2. runs N no-change refreshes (the first builds the incremental cache),
#      sleeping 1.1 s before each so the scan's wall-clock stamp moves on;
#   3. after refresh 1, after refresh (N+1)/2 and after refresh N, records:
#        stored_records  `eg export` record count (all physical versions);
#        store_bytes     `du -sb` of the data dir;
#        query_Ir        callgrind instructions of
#                        `eg query symbol <SYMBOL> --data-dir <copy>`;
#        query_sha       sha256 of that query's stdout (the answer itself,
#                        which a fix must not change);
#   4. per refresh, records:
#        records_added   physical versions the refresh wrote (growth in the
#                        `eg export` record count);
#        bytes_written   sum of write/pwrite64/writev/pwritev return values
#                        under `strace -f` (only when strace is installed).
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/refresh-convergence-callgrind.sh <repo-dir> [--refreshes N]
#       [--symbol NAME] [--eg <path>] [--out-dir <dir>]
#
# Reference workload:
#   serde_json https://github.com/serde-rs/json fb0e084, --symbol Value,
#   --refreshes 11.
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/refresh-convergence-baselines.md.
set -euo pipefail

repo=""
refreshes=11
symbol="Value"
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-refresh-convergence-perf"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --refreshes) refreshes="$2"; shift 2 ;;
    --symbol) symbol="$2"; shift 2 ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) repo="$1"; shift ;;
  esac
done
if [[ -z "$repo" ]]; then
  echo "usage: $0 <repo-dir> [--refreshes N] [--symbol NAME] [--eg <path>] [--out-dir <dir>]" >&2
  exit 2
fi
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
command -v callgrind_annotate >/dev/null || { echo "callgrind_annotate is required" >&2; exit 2; }
eg_bin="$(cd "$(dirname "$eg_bin")" && pwd)/$(basename "$eg_bin")"
repo="$(cd "$repo" && pwd)"
mkdir -p "$out_dir"
store="$out_dir/store"
rm -rf "$store" "$out_dir/query-copy"

"$eg_bin" scan "$repo" --out "$out_dir/graph.jsonl" >/dev/null 2>&1
"$eg_bin" ingest "$out_dir/graph.jsonl" --adapter embedded --data-dir "$store" >/dev/null 2>&1

export_count() {
  "$eg_bin" export --data-dir "$store" --out "$out_dir/export.jsonl" 2>&1 \
    | grep -o 'exported [0-9]*' | awk '{print $2}'
}

measure() {
  local n="$1"
  local records bytes ir sha
  records=$(export_count)
  bytes=$(du -sb "$store" | awk '{print $1}')
  rm -rf "$out_dir/query-copy" && cp -r "$store" "$out_dir/query-copy"
  valgrind --tool=callgrind --callgrind-out-file="$out_dir/query.$n.callgrind" \
    "$eg_bin" query symbol "$symbol" --data-dir "$out_dir/query-copy" --format json \
    >"$out_dir/query.$n.json" 2>/dev/null || true
  ir=$(callgrind_annotate "$out_dir/query.$n.callgrind" 2>/dev/null \
    | grep "PROGRAM TOTALS" | awk '{gsub(",","",$1); print $1}')
  sha=$(sha256sum "$out_dir/query.$n.json" | cut -c1-16)
  echo "after_refreshes=$n stored_records=$records store_bytes=$bytes query_Ir=$ir query_sha=$sha"
}

mid=$(( (refreshes + 1) / 2 ))
previous=$(export_count)
for ((n = 1; n <= refreshes; n++)); do
  sleep 1.1
  if command -v strace >/dev/null; then
    strace -f -qq -e trace=write,pwrite64,writev,pwritev -o "$out_dir/strace.out" \
      "$eg_bin" refresh "$repo" --data-dir "$store" --format json >"$out_dir/refresh.json" 2>/dev/null
    written=$(awk '{ if (match($0, /= [0-9]+$/)) t += substr($0, RSTART + 2) } END { print t + 0 }' \
      "$out_dir/strace.out")
  else
    "$eg_bin" refresh "$repo" --data-dir "$store" --format json >"$out_dir/refresh.json" 2>/dev/null
    written="n/a"
  fi
  rebuilt=$(grep -o '"rebuilt_count": *[0-9]*' "$out_dir/refresh.json" | grep -o '[0-9]*$')
  current=$(export_count)
  echo "refresh=$n rebuilt_files=$rebuilt records_added=$((current - previous)) bytes_written=$written"
  previous=$current
  if [[ $n -eq 1 || $n -eq $mid || $n -eq $refreshes ]]; then
    measure "$n"
  fi
done
