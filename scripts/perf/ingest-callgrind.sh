#!/usr/bin/env bash
# Deterministic-counter harness for the `eg ingest --adapter embedded` write
# path over a `scan-history` graph (Ledger).
#
# For each requested history window it:
#   1. replays `eg scan-history <repo> --max-commits N` into a graph JSONL;
#   2. ingests that graph into a FRESH temporary `--data-dir` under valgrind
#      callgrind and reads three deterministic counters off the profile:
#        Ir          total instructions executed;
#        write_tx    AletheiaDB write transactions committed (calls to
#                    `WriteTransaction::commit_with_timestamp`) — each one
#                    waits out a group-commit window, so this is the counter
#                    that drives ingest wall-clock;
#        edge_reads  `AletheiaDB::get_edge` calls (physical edge records read);
#   3. re-ingests the same graph into the populated store (the all-`unchanged`
#      idempotent path) uninstrumented, and checks the ingest report;
#   4. exports the store with `eg export` and prints its sha256, so a
#      before/after pair proves the persisted store is byte-identical.
#
# Wall-clock is NOT a counter here (shared vCPUs); `--wall` adds one
# uninstrumented timed ingest per window as corroboration only.
#
# Usage:
#   scripts/perf/ingest-callgrind.sh <repo-dir> [--commits "10 25 50"] [--wall]
#                                    [--eg <path-to-eg>] [--out-dir <dir>]
#
# Reference workload (clone once, check out the pinned commit):
#   itoa  https://github.com/dtolnay/itoa  9339ca99a43c550b5ee36e2afe524d1c90413461
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/ingest-baselines.md.
set -euo pipefail

repo=""
commits="10 25 50"
wall=0
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-ingest-perf"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --commits) commits="$2"; shift 2 ;;
    --wall) wall=1; shift ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) repo="$1"; shift ;;
  esac
done
if [[ -z "$repo" ]]; then
  echo "usage: $0 <repo-dir> [--commits \"10 25 50\"] [--wall] [--eg <path>] [--out-dir <dir>]" >&2
  exit 2
fi
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
command -v callgrind_annotate >/dev/null || { echo "callgrind_annotate is required" >&2; exit 2; }
mkdir -p "$out_dir"
name="$(basename "$repo")"
head_sha="$(git -C "$repo" rev-parse HEAD 2>/dev/null || echo unknown)"

# Sums the call counts recorded against every caller of the function whose
# fully-qualified name ends with "$2" in the caller tree "$1".
calls_into() {
  awk -v target="$2" '
    /^ *[0-9,]+ \( *[0-9.]+%\)  </ {
      if (match($0, /\(([0-9,]+)x\)/)) {
        n = substr($0, RSTART + 1, RLENGTH - 3); gsub(",", "", n); pending += n
      }
      next
    }
    /^ *[0-9,]+ \( *[0-9.]+%\)  \*  / {
      line = $0; sub(/ \[.*$/, "", line)
      if (substr(line, length(line) - length(target) + 1) == target) { total += pending }
      pending = 0; next
    }
    /^$/ { pending = 0 }
    END { print total + 0 }
  ' "$1"
}

for n in $commits; do
  tag="$name.c$n"
  graph="$out_dir/$tag.history.jsonl"
  "$eg_bin" scan-history "$repo" --max-commits "$n" --out "$graph" --no-index \
    >"$out_dir/$tag.scan.log" 2>&1
  records="$(wc -l <"$graph" | tr -d ' ')"

  store="$out_dir/$tag.store"
  rm -rf "$store"
  cg_out="$out_dir/callgrind.$tag.out"
  valgrind --tool=callgrind --callgrind-out-file="$cg_out" \
    "$eg_bin" ingest "$graph" --adapter embedded --data-dir "$store" --no-index \
    >"$out_dir/$tag.ingest.log" 2>"$out_dir/callgrind.$tag.log"
  grep -q '^failed: 0$' "$out_dir/$tag.ingest.log" \
    || { echo "ingest failed for $tag" >&2; cat "$out_dir/$tag.ingest.log" >&2; exit 1; }
  tree="$out_dir/callgrind.$tag.tree"
  callgrind_annotate --tree=caller --inclusive=yes --threshold=100 "$cg_out" >"$tree" 2>/dev/null
  ir="$(grep -E '^summary:' "$cg_out" | awk '{print $2}')"
  write_tx="$(calls_into "$tree" 'WriteTransaction::commit_with_timestamp')"
  edge_reads="$(calls_into "$tree" 'AletheiaDB>::get_edge')"

  # Idempotent re-ingest: every record must come back `unchanged`.
  "$eg_bin" ingest "$graph" --adapter embedded --data-dir "$store" --no-index \
    >"$out_dir/$tag.reingest.log" 2>/dev/null
  reingest="$(grep -E '^(inserted|unchanged|failed):' "$out_dir/$tag.reingest.log" | tr '\n' ' ')"

  "$eg_bin" export --data-dir "$store" --out "$out_dir/$tag.export.jsonl" >/dev/null 2>&1
  export_sha="$(sha256sum "$out_dir/$tag.export.jsonl" | cut -d' ' -f1)"

  echo "ingest repo=$name head=$head_sha commits=$n records=$records Ir=$ir write_tx=$write_tx edge_reads=$edge_reads reingest=[${reingest% }] export_sha256=$export_sha"

  if [[ "$wall" -eq 1 ]]; then
    rm -rf "$store.wall"
    start="$(date +%s.%N)"
    "$eg_bin" ingest "$graph" --adapter embedded --data-dir "$store.wall" --no-index >/dev/null 2>&1
    end="$(date +%s.%N)"
    echo "wall repo=$name commits=$n seconds=$(echo "$end - $start" | bc)"
    rm -rf "$store.wall"
  fi
done
