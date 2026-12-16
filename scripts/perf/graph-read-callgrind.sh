#!/usr/bin/env bash
# Deterministic-counter harness for reading graph JSONL (Ledger).
#
# Every `--graph` query lane, `eg validate`, `eg ingest` and the `.idx`
# sidecar fallback turn each JSONL line into a `GraphRecord` through
# `schema_version::read_record_line`. `GraphRecord` is an internally tagged
# serde enum (`"record_type"`), so the derived `Deserialize` cannot know the
# variant until it has seen the tag: it first buffers the whole record into
# serde's private `Content` tree (`TaggedContentVisitor::visit_map`), then
# replays that tree into the variant's fields.
#
# For each corpus size it:
#   1. scans the reference repositories (`eg scan`, uninstrumented) and
#      concatenates them into multi-repository graphs of growing size:
#        r1  semver
#        r2  semver + serde_json
#        r4  itoa + semver + serde_json + ripgrep
#      and replays `eg scan-history semver --max-commits 100` (a
#      delta-encoded history graph);
#   2. runs these commands under valgrind callgrind:
#        who-imports.<size>  `query who-imports crate::identifier --graph`
#        context.<size>      `query context Version --graph`
#        context.history     `query context Version --graph` over the history
#        ingest.r4           `ingest --adapter dry-run` of the r4 graph
#   3. reads deterministic counters off each profile:
#        Ir         total instructions executed;
#        lines      calls into `read_record_line` (records parsed);
#        buffered   calls into `TaggedContentVisitor::visit_map` (records
#                   buffered into a `Content` tree before being decoded);
#        allocs     calls into `__rust_alloc` (heap allocations);
#      and with `--dhat`, total bytes and blocks allocated (valgrind dhat)
#      for who-imports.r4;
#   4. prints one sha256 over a set of lanes run over every graph, plus the
#      dry-run ingest summary, `eg validate`, and a full `eg export` of an
#      embedded ingest of the r4 graph, so a before/after pair proves the
#      answers are byte-identical.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/graph-read-callgrind.sh <corpus-dir> [--dhat]
#                                        [--eg <path-to-eg>] [--out-dir <dir>]
#
# <corpus-dir> holds the reference workload (clone once, check out the pins):
#   itoa     https://github.com/dtolnay/itoa         9339ca9
#   semver   https://github.com/dtolnay/semver       280ebcb
#   json     https://github.com/serde-rs/json        fb0e084
#   ripgrep  https://github.com/BurntSushi/ripgrep   3e85c6c
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/graph-read-baselines.md.
set -euo pipefail

corpus=""
dhat=0
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-graph-read-perf"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dhat) dhat=1; shift ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) corpus="$1"; shift ;;
  esac
done
if [[ -z "$corpus" ]]; then
  echo "usage: $0 <corpus-dir> [--dhat] [--eg <path>] [--out-dir <dir>]" >&2
  exit 2
fi
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
command -v callgrind_annotate >/dev/null || { echo "callgrind_annotate is required" >&2; exit 2; }
eg_bin="$(cd "$(dirname "$eg_bin")" && pwd)/$(basename "$eg_bin")"
mkdir -p "$out_dir"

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

profiled() { # <label> <eg args...>
  local label="$1" cg="$out_dir/callgrind.$1.out"
  shift
  local rc=0
  valgrind --tool=callgrind --callgrind-out-file="$cg" "$eg_bin" "$@" \
    >"$out_dir/$label.out" 2>"$out_dir/$label.cg.log" || rc=$?
  callgrind_annotate --tree=caller --inclusive=yes --threshold=100 "$cg" >"$cg.tree" 2>/dev/null
  local ir lines buffered allocs
  ir="$(grep -E '^summary:' "$cg" | awk '{print $2}')"
  allocs="$(calls_into "$cg.tree" '__rustc::__rust_alloc')"
  lines="$(calls_into "$cg.tree" 'schema_version::read_record_line')"
  buffered="$(calls_into "$cg.tree" 'TaggedContentVisitor<T> as serde_core::de::Visitor>::visit_map')"
  echo "graph-read $label rc=$rc Ir=$ir lines=$lines buffered=$buffered allocs=$allocs"
}

dhat_run() { # <label> <eg args...>
  local label="$1" dh="$out_dir/dhat.$1.json"
  shift
  valgrind --tool=dhat --dhat-out-file="$dh" "$eg_bin" "$@" \
    >/dev/null 2>"$out_dir/$label.dhat.log" || true
  local total
  total="$(grep -E 'Total: ' "$out_dir/$label.dhat.log" | head -1)"
  echo "graph-read $label dhat_bytes=$(sed -E 's/.*Total: +([0-9,]+) bytes in ([0-9,]+) blocks.*/\1/' <<<"$total") dhat_blocks=$(sed -E 's/.*Total: +([0-9,]+) bytes in ([0-9,]+) blocks.*/\2/' <<<"$total")"
}

# Masks the scratch paths that `validate`/`ingest` echo.
mask_paths() { sed -e "s#$out_dir/[^\"[:space:]]*#<dir>#g"; }

for repo in itoa semver json ripgrep; do
  [[ -f "$out_dir/$repo.graph.jsonl" ]] \
    || "$eg_bin" scan "$corpus/$repo" --out "$out_dir/$repo.graph.jsonl" --no-index >"$out_dir/$repo.scan.log" 2>&1
done
cat "$out_dir/semver.graph.jsonl" >"$out_dir/r1.jsonl"
cat "$out_dir/semver.graph.jsonl" "$out_dir/json.graph.jsonl" >"$out_dir/r2.jsonl"
cat "$out_dir/itoa.graph.jsonl" "$out_dir/semver.graph.jsonl" "$out_dir/json.graph.jsonl" \
  "$out_dir/ripgrep.graph.jsonl" >"$out_dir/r4.jsonl"
history="$out_dir/semver.c100.history.jsonl"
[[ -f "$history" ]] \
  || "$eg_bin" scan-history "$corpus/semver" --max-commits 100 --out "$history" --no-index \
    >"$out_dir/history.scan.log" 2>&1
# Every lane cold-scans the JSONL: no `<graph>.idx` sidecar (issue #447) may
# exist, or a lane would seek instead and the sizes would not compare.
rm -f "$out_dir"/*.jsonl.idx
for size in r1 r2 r4; do
  echo "graph-read $size records=$(wc -l <"$out_dir/$size.jsonl")"
done
echo "graph-read history records=$(wc -l <"$history")"

for size in r1 r2 r4; do
  profiled "who-imports.$size" query who-imports crate::identifier --graph "$out_dir/$size.jsonl"
  profiled "context.$size" query context Version --graph "$out_dir/$size.jsonl"
done
profiled context.history query context Version --graph "$history"
profiled ingest.r4 ingest "$out_dir/r4.jsonl" --adapter dry-run --no-index
if [[ $dhat -eq 1 ]]; then
  dhat_run who-imports.r4 query who-imports crate::identifier --graph "$out_dir/r4.jsonl"
fi

# Equivalence: the answers, not just the counters.
eq="$out_dir/equivalence.txt"
: >"$eq"
queries=(
  "context Version"
  "context Version --all-history"
  "symbol Version"
  "symbol Version --all-history"
  "symbol parse --format json"
  "symbols *Error*"
  "deps Version"
  "who-imports crate::identifier"
  "file src/lib.rs"
  "public-api"
  "lifeline Version"
  "symbol definitely_not_a_symbol_ledger"
)
for graph in "$out_dir/r4.jsonl" "$history"; do
  for q in "${queries[@]}"; do
    set +e
    # shellcheck disable=SC2086 # word-splitting the query is the point
    "$eg_bin" query $q --graph "$graph" >"$out_dir/q.out" 2>"$out_dir/q.err"
    rc=$?
    set -e
    { echo "== query $q $(basename "$graph") rc=$rc"; cat "$out_dir/q.out"; mask_paths <"$out_dir/q.err"; } >>"$eq"
  done
  set +e
  "$eg_bin" validate "$graph" >"$out_dir/q.out" 2>&1
  rc=$?
  set -e
  { echo "== validate $(basename "$graph") rc=$rc"; mask_paths <"$out_dir/q.out"; } >>"$eq"
done
{ echo "== ingest dry-run r4"; mask_paths <"$out_dir/ingest.r4.out"; } >>"$eq"
store="$out_dir/r4.store"
rm -rf "$store"
"$eg_bin" ingest "$out_dir/r4.jsonl" --adapter embedded --data-dir "$store" --no-index >"$out_dir/q.out" 2>&1 || true
{ echo "== ingest embedded r4"; grep -E '^(succeeded|unchanged|failed):' "$out_dir/q.out"; } >>"$eq"
"$eg_bin" export --data-dir "$store" --out "$out_dir/export.jsonl" >/dev/null 2>&1 || true
# The embedded ingest stamps the ingest time into inferred valid_time
# (inferred_from_transaction_time), and the scan stamps scanned_at and
# coverage_generation into the graph itself; mask them so the export of two
# runs compares.
{ echo "== export lines=$(wc -l <"$out_dir/export.jsonl")"
  sed -E 's/"valid_time":"[^"]*","valid_time_source":"inferred_from_transaction_time"/"valid_time":"<t>","valid_time_source":"inferred_from_transaction_time"/g; s/"(ingested_at|producer_started_at|scanned_at|coverage_generation)":"[^"]*"/"\1":"<t>"/g' \
    "$out_dir/export.jsonl"; } >>"$eq"
rm -rf "$store"
echo "graph-read equivalence_sha256=$(sha256sum "$eq" | cut -d' ' -f1)"
