#!/usr/bin/env bash
# Deterministic-counter harness for a one-file-edit `eg refresh` (Bolt).
#
# This is the edit loop of `eg refresh` and `eg refresh --watch`: a warm file
# cache, one changed source file, everything else reused. The harness
#
#   1. copies the repository, scans it and ingests the graph into a FRESH
#      temporary store (never point it at a store you care about);
#   2. runs one refresh to build the incremental cache;
#   3. appends one function to one source file of the copy;
#   4. runs the refresh of that edit from the same saved store under callgrind,
#      with --dhat again under DHAT, and with strace installed once more to sum
#      the bytes it reads and writes.
#
# It prints one line per tool, then two hashes that a before/after pair must
# share: the exported store and the incremental cache. Both mask wall-clock
# stamps (`producer_started_at`, `valid_time`, `scanned_at`,
# `coverage_generation`, `transaction_time`) and what is derived from them (a
# tombstone's own `id`). The cache is hashed as parsed JSON, so its whitespace
# does not count.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/refresh-edit-callgrind.sh <repo-dir> [--file <repo-relative>]
#       [--dhat] [--eg <path>] [--out-dir <dir>]
#
# Reference workloads (pins in scan-callgrind.sh):
#   ripgrep     --file crates/core/search.rs   (the default)
#   serde_json  --file src/de.rs
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/refresh-edit-baselines.md.
set -euo pipefail

usage="usage: $0 <repo-dir> [--file <repo-relative>] [--dhat] [--eg <path>] [--out-dir <dir>]"
repo=""
edit_file="crates/core/search.rs"
dhat=0
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-refresh-edit-perf"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --file) edit_file="$2"; shift 2 ;;
    --dhat) dhat=1; shift ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) repo="$1"; shift ;;
  esac
done
[[ -n "$repo" ]] || { echo "$usage" >&2; exit 2; }
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
command -v python3 >/dev/null || { echo "python3 is required" >&2; exit 2; }
[[ -f "$repo/$edit_file" ]] || { echo "no such file: $repo/$edit_file" >&2; exit 2; }
eg_bin="$(cd "$(dirname "$eg_bin")" && pwd)/$(basename "$eg_bin")"
name="$(basename "$repo")"
work="$out_dir/$name"
rm -rf "$work"
mkdir -p "$work"
cp -r "$repo" "$work/repo"

"$eg_bin" scan "$work/repo" --out "$work/graph.jsonl" >/dev/null 2>&1
"$eg_bin" ingest "$work/graph.jsonl" --adapter embedded --data-dir "$work/saved" >/dev/null 2>&1
"$eg_bin" refresh "$work/repo" --data-dir "$work/saved" --no-history >/dev/null 2>&1
printf '\npub fn perf_harness_edit() {}\n' >>"$work/repo/$edit_file"

# refresh_with <tool-command...>: refreshes a fresh copy of the saved store.
refresh_with() {
  rm -rf "$work/store"
  cp -r "$work/saved" "$work/store"
  "$@" "$eg_bin" refresh "$work/repo" --data-dir "$work/store" --no-history \
    --format json >"$work/report.json" 2>"$work/stderr.txt"
}

refresh_with valgrind --tool=callgrind --callgrind-out-file="$work/refresh.callgrind"
ir=$(awk '/^(summary|totals):/ { print $2; exit }' "$work/refresh.callgrind")
rebuilt=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["rebuilt_count"])' "$work/report.json")
echo "workload=refresh-edit repo=$name rebuilt_files=$rebuilt tool=callgrind instructions=$ir"

"$eg_bin" export --data-dir "$work/store" --out "$work/export.jsonl" >/dev/null 2>&1
python3 - "$work/export.jsonl" "$work/store/codegraph-cache.json" <<'PY'
import hashlib, json, sys

CLOCK = {"producer_started_at", "valid_time", "scanned_at", "coverage_generation", "transaction_time"}

def mask(value):
    if isinstance(value, dict):
        tombstone = "deleted_id" in value
        return {k: "<masked>" if k in CLOCK or (tombstone and k == "id") else mask(v)
                for k, v in value.items()}
    if isinstance(value, list):
        return [mask(v) for v in value]
    return value

def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()

with open(sys.argv[1]) as export:
    lines = sorted(json.dumps(mask(json.loads(line)), sort_keys=True) for line in export)
print(f"equivalence store_records={len(lines)} store_sha256={digest(chr(10).join(lines))}")
with open(sys.argv[2]) as cache:
    print(f"equivalence cache_sha256={digest(json.dumps(mask(json.load(cache)), sort_keys=True))}")
PY

if [[ $dhat -eq 1 ]]; then
  refresh_with valgrind --tool=dhat --dhat-out-file="$work/refresh.dhat"
  awk -v n="$name" '/Total:/ { t = $0 } /At t-gmax:/ { g = $0 } END {
    sub(/.*Total: */, "", t); sub(/.*At t-gmax: */, "", g)
    print "workload=refresh-edit repo=" n " tool=dhat total=\"" t "\" peak=\"" g "\"" }' "$work/stderr.txt"
fi

if command -v strace >/dev/null; then
  refresh_with strace -f -qq -o "$work/strace.txt" \
    -e trace=read,pread64,readv,write,pwrite64,writev,pwritev
  python3 - "$work/strace.txt" "$name" <<'PY'
import re, sys

calls = {"read": [0, 0], "write": [0, 0]}
for line in open(sys.argv[1], errors="replace"):
    done = re.search(r"\b(p?(?:read|write)v?(?:64)?)(?:\(| resumed>).*= (\d+)$", line)
    if done:
        side = calls["read" if "read" in done[1] else "write"]
        side[0] += 1
        side[1] += int(done[2])
print(f"workload=refresh-edit repo={sys.argv[2]} tool=strace "
      f"reads={calls['read'][0]} read_bytes={calls['read'][1]} "
      f"writes={calls['write'][0]} written_bytes={calls['write'][1]}")
PY
fi
