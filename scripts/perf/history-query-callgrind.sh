#!/usr/bin/env bash
# Deterministic-counter harness for query lanes over a delta-encoded
# `scan-history` corpus (Ledger).
#
# A `scan-history` graph stores each record once per change and lists what
# disappeared on each commit's node (`history_delta`). Every read rebuilds
# the per-commit view (`history_delta::materialize_in_file_order` for a
# `--graph` file, `materialize_in_store_order` for a `--data-dir` store), so
# a query over N commits handles about N copies of the tree whatever its
# answer is.
#
# For each requested history window N it:
#   1. replays `eg scan-history <repo> --max-commits N` and a second
#      repository's history (`--second`, 50 commits) into graph JSONL,
#      uninstrumented, writes an agent-memory observation and decision citing
#      a real symbol, and concatenates the three into one mixed graph; the
#      same graph is ingested into a temporary store;
#   2. runs these lanes under valgrind callgrind:
#        context.graph  `query context <name> --graph <mixed graph>`
#        deps.graph     `query deps <name> --graph <mixed graph>`
#        context.store  `query context <name> --data-dir <store>`
#   3. reads deterministic counters off each profile:
#        Ir             total instructions executed;
#        serialize      calls into `GraphRecord as Serialize>::serialize`
#                       (a record rendered to JSON);
#      and with `--dhat`, total bytes and blocks allocated (valgrind dhat)
#      for context.graph;
#   4. prints one sha256 over a set of lanes, across corpus modes, run over
#      both the graph and the store, so a before/after pair proves the
#      answers are byte-identical.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/history-query-callgrind.sh <repo-dir> --second <repo-dir>
#                                           [--commits "100 200 400"]
#                                           [--name Version] [--dhat]
#                                           [--eg <path-to-eg>] [--out-dir <dir>]
#
# Reference workload (clone once, check out the pinned commits):
#   semver  https://github.com/dtolnay/semver  280ebcb   (the <repo-dir>)
#   itoa    https://github.com/dtolnay/itoa    9339ca9   (--second)
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/history-query-baselines.md.
set -euo pipefail

repo=""
second=""
commits="100 200 400"
name="Version"
dhat=0
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-history-query-perf"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --second) second="$2"; shift 2 ;;
    --commits) commits="$2"; shift 2 ;;
    --name) name="$2"; shift 2 ;;
    --dhat) dhat=1; shift ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) repo="$1"; shift ;;
  esac
done
if [[ -z "$repo" || -z "$second" ]]; then
  echo "usage: $0 <repo-dir> --second <repo-dir> [--commits \"100 200 400\"] [--name <symbol>] [--dhat] [--eg <path>] [--out-dir <dir>]" >&2
  exit 2
fi
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
command -v callgrind_annotate >/dev/null || { echo "callgrind_annotate is required" >&2; exit 2; }
eg_bin="$(cd "$(dirname "$eg_bin")" && pwd)/$(basename "$eg_bin")"
mkdir -p "$out_dir"
repo_name="$(basename "$repo")"
second_name="$(basename "$second")"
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

profiled_query() { # <label> <eg query args...>
  local label="$1" cg="$out_dir/callgrind.$1.out"
  shift
  valgrind --tool=callgrind --callgrind-out-file="$cg" "$eg_bin" query "$@" \
    >"$out_dir/$label.out" 2>"$out_dir/$label.cg.log"
  callgrind_annotate --tree=caller --inclusive=yes --threshold=100 "$cg" >"$cg.tree" 2>/dev/null
  local ir serialize
  ir="$(grep -E '^summary:' "$cg" | awk '{print $2}')"
  serialize="$(calls_into "$cg.tree" 'Serialize for aletheia_egregore::ir::GraphRecord>::serialize')"
  echo "history-query $label repo=$repo_name head=$head_sha Ir=$ir serialize=$serialize"
}

dhat_query() { # <label> <eg query args...>
  local label="$1" dh="$out_dir/dhat.$1.json"
  shift
  valgrind --tool=dhat --dhat-out-file="$dh" "$eg_bin" query "$@" \
    >/dev/null 2>"$out_dir/$label.dhat.log"
  local bytes blocks
  bytes="$(grep -E 'Total: ' "$out_dir/$label.dhat.log" | head -1 | sed -E 's/.*Total: +([0-9,]+) bytes in ([0-9,]+) blocks.*/\1/')"
  blocks="$(grep -E 'Total: ' "$out_dir/$label.dhat.log" | head -1 | sed -E 's/.*Total: +([0-9,]+) bytes in ([0-9,]+) blocks.*/\2/')"
  echo "history-query $label dhat_bytes=$bytes dhat_blocks=$blocks"
}

equivalence() { # <tag> <graph> <store>
  local tag="$1" graph="$2" store="$3" eq="$out_dir/$1.equivalence.txt" q rc src
  : >"$eq"
  local queries=(
    "context $name"
    "context $name --all-history"
    "symbol $name"
    "symbol $name --all-history"
    "symbol parse --format json"
    "deps $name"
    "who-imports crate::version"
    "churn"
    "lifeline $name"
    "public-api"
    "symbol definitely_not_a_symbol_ledger"
  )
  for src in "--graph $graph" "--data-dir $store"; do
    for q in "${queries[@]}"; do
      set +e
      # shellcheck disable=SC2086 # word-splitting the query is the point
      "$eg_bin" query $q $src >"$out_dir/q.out" 2>/dev/null
      rc=$?
      set -e
      { echo "== query $q ${src%% *} rc=$rc"; cat "$out_dir/q.out"; } >>"$eq"
    done
  done
  echo "history-query $tag equivalence_sha256=$(sha256sum "$eq" | cut -d' ' -f1)"
}

second_graph="$out_dir/$second_name.c50.history.jsonl"
[[ -f "$second_graph" ]] || "$eg_bin" scan-history "$second" --max-commits 50 --out "$second_graph" --no-index \
  >"$out_dir/$second_name.scan.log" 2>&1

for n in $commits; do
  tag="$repo_name.c$n"
  graph="$out_dir/$tag.history.jsonl"
  mixed="$out_dir/$tag.mixed.jsonl"
  memory="$out_dir/$tag.memory.jsonl"
  store="$out_dir/$tag.store"
  [[ -f "$graph" ]] || "$eg_bin" scan-history "$repo" --max-commits "$n" --out "$graph" --no-index \
    >"$out_dir/$tag.scan.log" 2>&1
  target_id="$(grep -m1 "\"name\":\"$name\"" "$graph" | sed -E 's/.*"id":"([^"]+)".*/\1/')"
  rm -f "$memory"
  "$eg_bin" write observation --agent-id ledger-harness --session-id history-query \
    --observed-at 2026-12-14T00:00:00Z --source-handle "src/lib.rs:sha256:00" \
    --text "history query harness observation" --confidence 0.5 \
    --evidence-target "$target_id" --out "$memory" >/dev/null
  "$eg_bin" write decision --agent-id ledger-harness --session-id history-query \
    --observed-at 2026-12-14T00:00:01Z --source-handle "src/lib.rs:sha256:00" \
    --decision "keep materialized order exact" --rationale "harness fixture" --scope repository \
    --confidence 0.5 --evidence-target "$target_id" --out "$memory" >/dev/null
  # `eg write` stamps the wall clock into producer_started_at; pin it so the
  # mixed graph (and every answer over it) is identical across runs.
  sed -i -E 's/"producer_started_at":"[^"]*"/"producer_started_at":"2026-12-14T00:00:02Z"/g' "$memory"
  cat "$graph" "$second_graph" "$memory" >"$mixed"
  rm -rf "$store" "$store.egregore-runtime"
  # One ingest per source, the way a store is built in practice.
  for part in "$graph" "$second_graph" "$memory"; do
    "$eg_bin" ingest "$part" --adapter embedded --data-dir "$store" --no-index >"$out_dir/$tag.ingest.log" 2>&1
    grep -q '^failed: 0$' "$out_dir/$tag.ingest.log" \
      || { echo "ingest of $part failed for $tag" >&2; cat "$out_dir/$tag.ingest.log" >&2; exit 1; }
  done
  echo "history-query $tag stored_records=$(wc -l <"$mixed") ($repo_name x$n + $second_name x50 + 2 memory)"

  profiled_query "$tag.context.graph" context "$name" --graph "$mixed"
  profiled_query "$tag.deps.graph" deps "$name" --graph "$mixed"
  profiled_query "$tag.context.store" context "$name" --data-dir "$store"
  if [[ "$dhat" -eq 1 ]]; then dhat_query "$tag.context.graph" context "$name" --graph "$mixed"; fi
  equivalence "$tag" "$mixed" "$store"
done
