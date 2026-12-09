#!/usr/bin/env bash
# Deterministic-counter harness for the `eg scan` workload (Bolt).
#
# Runs one `eg scan <repo>` under valgrind callgrind (instruction counts) and,
# with --dhat, under valgrind DHAT (allocation counts). Wall-clock time is NOT
# measured: it is inadmissible on shared vCPUs. Prints one summary line per
# tool plus a sha256 of the scan output with the four wall-clock stamps a scan
# writes (`producer_started_at`, `valid_time`, `scanned_at`,
# `coverage_generation`) masked, so a before/after pair can prove the graph is
# otherwise byte-identical.
#
# Usage:
#   scripts/perf/scan-callgrind.sh <repo-dir> [--dhat] [--eg <path-to-eg>] [--out-dir <dir>]
#
# Reference workloads (clone once, check out the pinned commit):
#   ripgrep     https://github.com/BurntSushi/ripgrep  3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f
#   serde_json  https://github.com/serde-rs/json       fb0e0849a5f39efdf2847519d762fd130ec9f290
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/scan-baselines.md.
set -euo pipefail

repo=""
dhat=0
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-scan-perf"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dhat) dhat=1; shift ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) repo="$1"; shift ;;
  esac
done
if [[ -z "$repo" ]]; then
  echo "usage: $0 <repo-dir> [--dhat] [--eg <path>] [--out-dir <dir>]" >&2
  exit 2
fi
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
mkdir -p "$out_dir"
name="$(basename "$repo")"
head_sha="$(git -C "$repo" rev-parse HEAD 2>/dev/null || echo unknown)"

graph_digest() {
  sed -E 's/"(producer_started_at|valid_time|scanned_at|coverage_generation)":"[^"]*"/"\1":"<masked>"/g' "$1" \
    | LC_ALL=C sort | sha256sum | cut -d' ' -f1
}

cg_out="$out_dir/callgrind.$name.out"
valgrind --tool=callgrind --callgrind-out-file="$cg_out" \
  "$eg_bin" scan "$repo" --out "$out_dir/$name.callgrind.jsonl" --no-index \
  >"$out_dir/callgrind.$name.log" 2>&1
ir="$(grep -E '^summary:' "$cg_out" | awk '{print $2}')"
records="$(wc -l <"$out_dir/$name.callgrind.jsonl" | tr -d ' ')"
echo "callgrind repo=$name head=$head_sha Ir=$ir records=$records graph_sha256=$(graph_digest "$out_dir/$name.callgrind.jsonl")"

if [[ "$dhat" -eq 1 ]]; then
  dh_log="$out_dir/dhat.$name.log"
  valgrind --tool=dhat --dhat-out-file="$out_dir/dhat.$name.json" \
    "$eg_bin" scan "$repo" --out "$out_dir/$name.dhat.jsonl" --no-index >"$dh_log" 2>&1
  total="$(grep -E 'Total:' "$dh_log" | head -1 | sed -E 's/.*Total: *//')"
  peak="$(grep -E 'At t-gmax:' "$dh_log" | head -1 | sed -E 's/.*At t-gmax: *//')"
  echo "dhat repo=$name total=[$total] t-gmax=[$peak]"
fi
