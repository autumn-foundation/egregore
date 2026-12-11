#!/usr/bin/env bash
# Deterministic-counter harness for the `eg query symbol --data-dir` read path
# over an embedded store built from a `scan-history` graph (Ledger).
#
# For each requested history window it:
#   1. replays `eg scan-history <repo> --max-commits N` into a graph JSONL and
#      ingests it into a FRESH temporary `--data-dir` (uninstrumented);
#   2. runs `eg query symbol <name> --data-dir <store>` under valgrind
#      callgrind and reads deterministic counters off the profile:
#        Ir          total instructions executed;
#        opens       AletheiaDB engine opens (calls to
#                    `AletheiaDB::with_unified_config`): each one is a full
#                    private store copy + WAL/index restore + lookup rebuild
#                    + shutdown, so this is the per-answer round-trip counter;
#        node_reads  `AletheiaDB::get_node` calls (physical node records read);
#   3. runs every query in the equivalence set (several names, corpus modes
#      and formats) uninstrumented and prints one sha256 over their combined
#      stdout + exit codes, so a before/after pair proves the answers are
#      byte-identical.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/query-symbol-callgrind.sh <repo-dir> [--commits "50 100 200"]
#                                          [--name Version] [--eg <path-to-eg>]
#                                          [--out-dir <dir>] [--keep-stores]
#                                          [--retired]
#
# `--retired` adds a second equivalence fixture that exercises the
# retired-node read (`deletion.basis: refresh` rows): a copy of the repo is
# bootstrapped with `eg init --no-embed --max-commits 30`, `src/display.rs`
# is deleted from the working tree, and `eg refresh` retires its symbols.
#
# Reference workload (clone once, check out the pinned commit):
#   semver  https://github.com/dtolnay/semver  280ebcb
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/query-symbol-baselines.md.
set -euo pipefail

repo=""
commits="50 100 200"
name="Version"
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-query-symbol-perf"
keep=0
retired=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --commits) commits="$2"; shift 2 ;;
    --name) name="$2"; shift 2 ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    --keep-stores) keep=1; shift ;;
    --retired) retired=1; shift ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) repo="$1"; shift ;;
  esac
done
if [[ -z "$repo" ]]; then
  echo "usage: $0 <repo-dir> [--commits \"50 100 200\"] [--name <symbol>] [--eg <path>] [--out-dir <dir>] [--keep-stores]" >&2
  exit 2
fi
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
command -v callgrind_annotate >/dev/null || { echo "callgrind_annotate is required" >&2; exit 2; }
mkdir -p "$out_dir"
repo_name="$(basename "$repo")"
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

# The equivalence set: names that hit (one and several identities), a name
# that misses, every current-state corpus mode, and both output formats.
equivalence_queries=(
  "symbol $name"
  "symbol $name --all-history"
  "symbol $name --at-head"
  "symbol $name --format json"
  "symbol parse"
  "symbol Prerelease"
  "symbol Comparator::matches"
  "symbol definitely_not_a_symbol_ledger"
)

for n in $commits; do
  tag="$repo_name.c$n"
  graph="$out_dir/$tag.history.jsonl"
  store="$out_dir/$tag.store"
  if [[ ! -d "$store" ]]; then
    "$eg_bin" scan-history "$repo" --max-commits "$n" --out "$graph" --no-index \
      >"$out_dir/$tag.scan.log" 2>&1
    "$eg_bin" ingest "$graph" --adapter embedded --data-dir "$store" --no-index \
      >"$out_dir/$tag.ingest.log" 2>&1
    grep -q '^failed: 0$' "$out_dir/$tag.ingest.log" \
      || { echo "ingest failed for $tag" >&2; cat "$out_dir/$tag.ingest.log" >&2; exit 1; }
  fi
  records="$(grep -E '^succeeded:' "$out_dir/$tag.ingest.log" | awk '{print $2}')"

  cg_out="$out_dir/callgrind.$tag.out"
  valgrind --tool=callgrind --callgrind-out-file="$cg_out" \
    "$eg_bin" query symbol "$name" --data-dir "$store" \
    >"$out_dir/$tag.symbol.out" 2>"$out_dir/callgrind.$tag.log"
  tree="$out_dir/callgrind.$tag.tree"
  callgrind_annotate --tree=caller --inclusive=yes --threshold=100 "$cg_out" >"$tree" 2>/dev/null
  ir="$(grep -E '^summary:' "$cg_out" | awk '{print $2}')"
  opens="$(calls_into "$tree" 'AletheiaDB>::with_unified_config')"
  node_reads="$(calls_into "$tree" 'AletheiaDB>::get_node')"

  eq="$out_dir/$tag.equivalence.txt"
  : >"$eq"
  for q in "${equivalence_queries[@]}"; do
    # shellcheck disable=SC2086 # word-splitting the query is the point
    set +e
    "$eg_bin" query $q --data-dir "$store" >"$out_dir/$tag.q.out" 2>/dev/null
    rc=$?
    set -e
    { echo "== $q rc=$rc"; cat "$out_dir/$tag.q.out"; } >>"$eq"
  done
  eq_sha="$(sha256sum "$eq" | cut -d' ' -f1)"

  echo "query-symbol repo=$repo_name head=$head_sha commits=$n records=$records name=$name Ir=$ir opens=$opens node_reads=$node_reads equivalence_sha256=$eq_sha"
  if [[ "$keep" -eq 0 ]]; then rm -rf "$store"; fi
done

if [[ "$retired" -eq 1 ]]; then
  work="$out_dir/retired.repo"
  store="$out_dir/retired.store"
  if [[ ! -d "$store" ]]; then
    rm -rf "$work"
    cp -r "$repo" "$work"
    "$eg_bin" init "$work" --data-dir "$store" --no-embed --max-commits 30 --format text \
      >"$out_dir/retired.init.log" 2>&1
    git -C "$work" rm -q src/display.rs
    sed -i 's/^mod display;//' "$work/src/lib.rs"
    "$eg_bin" refresh "$work" --data-dir "$store" --format text >"$out_dir/retired.refresh.log" 2>&1
  fi
  eq="$out_dir/retired.equivalence.txt"
  : >"$eq"
  for q in "symbol display::pad" "symbol display::pad --all-history" "symbol display::pad --at-head" \
           "symbol display::digits --format json" "symbol $name" "symbol $name --all-history" \
           "symbol pad"; do
    set +e
    # shellcheck disable=SC2086
    "$eg_bin" query $q --data-dir "$store" >"$out_dir/retired.q.out" 2>/dev/null
    rc=$?
    set -e
    { echo "== $q rc=$rc"; cat "$out_dir/retired.q.out"; } >>"$eq"
  done
  deleted_rows="$(grep -c '"status":"deleted"' "$eq" || true)"
  echo "query-symbol-retired repo=$repo_name deleted_rows=$deleted_rows equivalence_sha256=$(sha256sum "$eq" | cut -d' ' -f1)"
fi
