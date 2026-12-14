#!/usr/bin/env bash
# Deterministic-counter harness for `eg ingest` of a `scan-history` graph into
# a store that ALREADY holds (most of) it: the re-ingest / widened-window
# workload that keeps a history store current (Ledger).
#
# Each edge record is classified against every stored physical version that
# carries its stable ID (`classify_edge_with_index` in the bulk path,
# `compare_edge_record` per record). A history store holds one version per
# commit that observed the edge, so this is where re-ingest spends its reads.
#
# For each requested history window N it:
#   1. replays `eg scan-history <repo> --max-commits N` (and N+W, the widened
#      window) into graph JSONL files, uninstrumented;
#   2. runs `eg ingest` under valgrind callgrind three times:
#        fresh    the N-commit graph into an empty store;
#        reingest the same graph again into a copy (every record unchanged);
#        widen    the (N+W)-commit graph into a copy of the N-commit store
#                 (mostly unchanged, W commits' worth of new versions);
#      then adds agent-memory records (an observation and a decision citing a
#      real symbol) uninstrumented, so the lanes below see a mixed store;
#   3. reads deterministic counters off each profile:
#        Ir            total instructions executed;
#        edge_reads    calls into `read_edge_record_internal` (a stored edge
#                      version rebuilt into a GraphRecord);
#        clones        calls into `GraphRecord::clone`;
#        write_tx      calls into `WriteTransaction::commit_with_timestamp`;
#   4. prints one sha256 per store state over the ingest summary, a full
#      `eg export`, `eg inspect` (store path masked) and a set of query lanes
#      across corpus modes, so a before/after pair proves the stores and the
#      answers are byte-identical.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/reingest-callgrind.sh <repo-dir> [--commits "25 50 100"]
#                                      [--widen 10] [--name Version]
#                                      [--eg <path-to-eg>] [--out-dir <dir>]
#                                      [--keep]
#
# Reference workload (clone once, check out the pinned commit):
#   semver  https://github.com/dtolnay/semver  280ebcb
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/reingest-baselines.md.
set -euo pipefail

repo=""
commits="25 50 100"
widen=10
name="Version"
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-reingest-perf"
keep=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --commits) commits="$2"; shift 2 ;;
    --widen) widen="$2"; shift 2 ;;
    --name) name="$2"; shift 2 ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    --keep) keep=1; shift ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) repo="$1"; shift ;;
  esac
done
if [[ -z "$repo" ]]; then
  echo "usage: $0 <repo-dir> [--commits \"25 50 100\"] [--widen 10] [--name <symbol>] [--eg <path>] [--out-dir <dir>] [--keep]" >&2
  exit 2
fi
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
command -v callgrind_annotate >/dev/null || { echo "callgrind_annotate is required" >&2; exit 2; }
eg_bin="$(cd "$(dirname "$eg_bin")" && pwd)/$(basename "$eg_bin")"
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

# Profiles one `eg ingest <graph> --data-dir <store>` and prints its counters.
profiled_ingest() { # <label> <graph> <store>
  local label="$1" graph="$2" store="$3" cg="$out_dir/callgrind.$1.out"
  valgrind --tool=callgrind --callgrind-out-file="$cg" \
    "$eg_bin" ingest "$graph" --adapter embedded --data-dir "$store" --no-index \
    >"$out_dir/$label.ingest.log" 2>"$out_dir/$label.cg.log"
  grep -q '^failed: 0$' "$out_dir/$label.ingest.log" \
    || { echo "ingest failed for $label" >&2; cat "$out_dir/$label.ingest.log" >&2; exit 1; }
  callgrind_annotate --tree=caller --inclusive=yes --threshold=100 "$cg" >"$cg.tree" 2>/dev/null
  local ir edge_reads clones write_tx unchanged succeeded
  ir="$(grep -E '^summary:' "$cg" | awk '{print $2}')"
  edge_reads="$(calls_into "$cg.tree" 'EmbeddedAletheiaSink::read_edge_record_internal')"
  clones="$(calls_into "$cg.tree" 'GraphRecord as core::clone::Clone>::clone')"
  write_tx="$(calls_into "$cg.tree" 'WriteTransaction::commit_with_timestamp')"
  succeeded="$(grep -E '^succeeded:' "$out_dir/$label.ingest.log" | awk '{print $2}')"
  unchanged="$(grep -E '^unchanged:' "$out_dir/$label.ingest.log" | awk '{print $2}')"
  echo "reingest $label repo=$repo_name head=$head_sha succeeded=$succeeded unchanged=$unchanged Ir=$ir edge_reads=$edge_reads clones=$clones write_tx=$write_tx"
}

# Masks the store path that `inspect` echoes, so the sha is path-independent.
mask_paths() { sed -e "s#$out_dir/[^\"[:space:]]*#<store>#g"; }

# Masks `producer_started_at`: `eg write` stamps the wall clock into the
# agent-memory records the harness adds, so it differs on every run. Every
# other byte of the export is deterministic for an unchanged input.
mask_started_at() { sed -E 's/"producer_started_at":"[^"]*"/"producer_started_at":"<t>"/g'; }

equivalence() { # <label> <store>
  local label="$1" store="$2" eq="$out_dir/$1.equivalence.txt" q rc
  { echo "== ingest summary"; grep -E '^(succeeded|unchanged|failed):' "$out_dir/$label.ingest.log"; } >"$eq"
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
    "symbol definitely_not_a_symbol_ledger"
  )
  for q in "${queries[@]}"; do
    set +e
    # shellcheck disable=SC2086 # word-splitting the query is the point
    "$eg_bin" query $q --data-dir "$store" >"$out_dir/q.out" 2>/dev/null
    rc=$?
    set -e
    { echo "== query $q rc=$rc"; cat "$out_dir/q.out"; } >>"$eq"
  done
  set +e
  "$eg_bin" inspect --data-dir "$store" >"$out_dir/q.out" 2>/dev/null
  rc=$?
  set -e
  { echo "== inspect rc=$rc"; mask_paths <"$out_dir/q.out"; } >>"$eq"
  "$eg_bin" export --data-dir "$store" --out "$out_dir/export.jsonl" >/dev/null 2>&1
  { echo "== export lines=$(wc -l <"$out_dir/export.jsonl")"; mask_started_at <"$out_dir/export.jsonl"; } >>"$eq"
  echo "reingest $label equivalence_sha256=$(sha256sum "$eq" | cut -d' ' -f1)"
}

add_memory() { # <graph> <store> <memory-jsonl>
  local graph="$1" store="$2" memory="$3" target_id
  target_id="$(grep -m1 "\"name\":\"$name\"" "$graph" | sed -E 's/.*"id":"([^"]+)".*/\1/')"
  rm -f "$memory"
  "$eg_bin" write observation --agent-id ledger-harness --session-id reingest \
    --observed-at 2026-12-13T00:00:00Z --source-handle "src/lib.rs:sha256:00" \
    --text "reingest harness observation" --confidence 0.5 \
    --evidence-target "$target_id" --out "$memory" >/dev/null
  "$eg_bin" write decision --agent-id ledger-harness --session-id reingest \
    --observed-at 2026-12-13T00:00:01Z --source-handle "src/lib.rs:sha256:00" \
    --decision "keep classification exact" --rationale "harness fixture" --scope repository \
    --confidence 0.5 --evidence-target "$target_id" --out "$memory" >/dev/null
  "$eg_bin" ingest "$memory" --adapter embedded --data-dir "$store" --no-index \
    >"$out_dir/memory.ingest.log" 2>&1
  grep -q '^failed: 0$' "$out_dir/memory.ingest.log" \
    || { echo "memory ingest failed" >&2; cat "$out_dir/memory.ingest.log" >&2; exit 1; }
}

for n in $commits; do
  tag="$repo_name.c$n"
  wide=$((n + widen))
  graph="$out_dir/$tag.history.jsonl"
  wide_graph="$out_dir/$repo_name.c$wide.history.jsonl"
  [[ -f "$graph" ]] || "$eg_bin" scan-history "$repo" --max-commits "$n" --out "$graph" --no-index \
    >"$out_dir/$tag.scan.log" 2>&1
  [[ -f "$wide_graph" ]] || "$eg_bin" scan-history "$repo" --max-commits "$wide" --out "$wide_graph" --no-index \
    >"$out_dir/$repo_name.c$wide.scan.log" 2>&1
  echo "reingest $tag graph_records=$(wc -l <"$graph") wide_commits=$wide wide_graph_records=$(wc -l <"$wide_graph")"

  store="$out_dir/$tag.store"
  rm -rf "$store" "$store.reingest" "$store.widen"
  profiled_ingest "$tag.fresh" "$graph" "$store"
  cp -r "$store" "$store.reingest"
  cp -r "$store" "$store.widen"
  profiled_ingest "$tag.reingest" "$graph" "$store.reingest"
  profiled_ingest "$tag.widen" "$wide_graph" "$store.widen"

  for state in fresh reingest widen; do
    s="$store"; [[ "$state" == fresh ]] || s="$store.$state"
    add_memory "$graph" "$s" "$out_dir/$tag.memory.jsonl"
    equivalence "$tag.$state" "$s"
  done
  if [[ "$keep" -eq 0 ]]; then rm -rf "$store" "$store.reingest" "$store.widen"; fi
done
