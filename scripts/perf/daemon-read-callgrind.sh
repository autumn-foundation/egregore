#!/usr/bin/env bash
# Deterministic-counter harness for daemon query reads (Ledger).
#
# Every `POST /v1/query` verb on `egregored` reads the whole store under the
# shared sink read lock and, over a `scan-history` ingest, rebuilds every
# commit's full state from the stored deltas. The single write worker takes the
# same lock exclusively, so whatever a reader does under the guard is time the
# writer (and, with a writer queued, every later reader) waits.
#
# For each corpus size it:
#   1. builds a multi-repository embedded store with one ingest per source
#      (uninstrumented):
#        h50   semver `scan-history --max-commits 50`  + itoa + serde_json scans
#        h100  semver `scan-history --max-commits 100` + itoa + serde_json scans
#        h300  semver `scan-history --max-commits 300` + itoa + serde_json scans
#   2. serves a private copy with `eg daemon run` under valgrind callgrind,
#      collecting only inside `handle_query`, and issues one request per verb:
#        symbol  `symbol_by_name`          (load_all_records_for_verb)
#        obs     `observations_for_symbol` (load_cross_domain_records)
#   3. reads deterministic counters off each profile:
#        Ir         instructions for the whole request;
#        phys_ir    inclusive Ir of `read_all_records_physical` (the store read);
#        mat_ir     inclusive Ir of `materialize_in_store_order_with`
#                   (rebuilding delta-encoded history from the owned records);
#        guard_ir   Ir executed while the sink read guard is held: phys_ir,
#                   plus mat_ir when the rebuild runs under the guard (the
#                   harness decides which from the daemon source, see
#                   `rebuild_under_guard`);
#        allocs     calls into `__rust_alloc`;
#   4. writes every answer (snapshot field masked) to `equivalence.txt` and
#      prints its sha256, so a before/after pair proves the answers are
#      byte-identical.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/daemon-read-callgrind.sh <corpus-dir> [--eg <path-to-eg>]
#                                         [--out-dir <dir>] [--equivalence-only]
#                                         [--src <checkout-the-binary-was-built-from>]
#
# <corpus-dir> holds the reference workload (clone once, check out the pins):
#   itoa     https://github.com/dtolnay/itoa         9339ca9
#   semver   https://github.com/dtolnay/semver       280ebcb
#   json     https://github.com/serde-rs/json        fb0e084
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/daemon-read-baselines.md.
set -euo pipefail

corpus=""
profile=1
eg_bin="target/release/eg"
src_dir="$(cd "$(dirname "$0")/../.." && pwd)"
out_dir="${TMPDIR:-/tmp}/eg-daemon-read-perf"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --equivalence-only) profile=0; shift ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    --src) src_dir="$2"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) corpus="$1"; shift ;;
  esac
done
if [[ -z "$corpus" ]]; then
  echo "usage: $0 <corpus-dir> [--eg <path>] [--out-dir <dir>] [--equivalence-only]" >&2
  exit 2
fi
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
command -v callgrind_annotate >/dev/null || { echo "callgrind_annotate is required" >&2; exit 2; }
command -v callgrind_control >/dev/null || { echo "callgrind_control is required" >&2; exit 2; }
command -v curl >/dev/null || { echo "curl is required" >&2; exit 2; }
command -v python3 >/dev/null || { echo "python3 is required" >&2; exit 2; }
eg_bin="$(cd "$(dirname "$eg_bin")" && pwd)/$(basename "$eg_bin")"
corpus="$(cd "$corpus" && pwd)"
mkdir -p "$out_dir"
out_dir="$(cd "$out_dir" && pwd)"

sizes=(50 100 300)
port=47931

# Builds the store for one size once; later runs reuse it.
build_store() {
  local commits="$1" store="$out_dir/h$1.store"
  [[ -d "$store" ]] && return 0
  "$eg_bin" scan-history "$corpus/semver" --max-commits "$commits" --no-index \
    --out "$out_dir/semver$commits.jsonl" >/dev/null 2>&1
  [[ -f "$out_dir/itoa.jsonl" ]] || "$eg_bin" scan "$corpus/itoa" --no-index \
    --out "$out_dir/itoa.jsonl" >/dev/null 2>&1
  [[ -f "$out_dir/json.jsonl" ]] || "$eg_bin" scan "$corpus/json" --no-index \
    --out "$out_dir/json.jsonl" >/dev/null 2>&1
  local graph
  for graph in "semver$commits" itoa json; do
    "$eg_bin" ingest "$out_dir/$graph.jsonl" --adapter embedded --data-dir "$store" \
      --no-index >/dev/null 2>&1
  done
}

# Starts a daemon over a private copy of the store; prints its PID.
# $1 size, $2 "cg" to run under callgrind, $3 callgrind output file.
start_daemon() {
  local commits="$1" mode="$2" cg_out="${3:-}" served="$out_dir/served"
  rm -rf "$served" "$served.egregore-runtime"
  cp -r "$out_dir/h$commits.store" "$served"
  if [[ "$mode" == cg ]]; then
    valgrind --tool=callgrind --callgrind-out-file="$cg_out" \
      --toggle-collect='*handle_query*' \
      "$eg_bin" daemon run --data-dir "$served" --port "$port" \
      >"$out_dir/daemon.log" 2>&1 &
  else
    "$eg_bin" daemon run --data-dir "$served" --port "$port" >"$out_dir/daemon.log" 2>&1 &
  fi
  local pid=$!
  local _
  for _ in $(seq 240); do
    if [[ -f "$served.egregore-runtime/egregored.json" ]] &&
      curl -s -o /dev/null "http://127.0.0.1:$port/v1/health"; then
      echo "$pid"
      return 0
    fi
    sleep 1
  done
  echo "daemon did not start; see $out_dir/daemon.log" >&2
  kill "$pid" 2>/dev/null || true
  exit 1
}

stop_daemon() {
  kill -TERM "$1" 2>/dev/null || true
  wait "$1" 2>/dev/null || true
}

token() {
  python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["token"])' \
    "$out_dir/served.egregore-runtime/egregored.json"
}

# POSTs one verb request; prints the response body.
query() {
  local verb="$1" params="$2"
  curl -s -H "Authorization: Bearer $(token)" -H 'content-type: application/json' \
    "http://127.0.0.1:$port/v1/query" \
    -d "{\"request_id\":\"ledger\",\"verb\":\"$verb\",\"params\":$params,\"budget\":{\"timeout_ms\":3600000,\"max_results\":5000}}"
}

verbs=(
  "symbol|symbol_by_name|{\"name\":\"eval::matches_req\"}"
  "obs|observations_for_symbol|{\"name\":\"eval::matches_req\"}"
)

# Inclusive Ir of the function whose name ends with "$2" in profile "$1".
inclusive() {
  callgrind_annotate --inclusive=yes --threshold=100 "$1" 2>/dev/null |
    awk -v pat="$2" '!done && $0 ~ pat"( |$|\\[)" {gsub(",", "", $1); print $1; done = 1}'
}

# 0 when the daemon source the binary was built from rebuilds history after
# releasing the store lock, else 1. Release inlining folds the snapshot read,
# the store read and the rebuild into one frame, so the call tree cannot show
# where the guard ends; the unit test
# `a_store_snapshot_rebuilds_history_after_releasing_the_store_lock` proves
# it for the code that has `all_records_rebuilt_by`. Pass `--src <checkout>`
# when the binary was built from another checkout than this one.
rebuild_under_guard() {
  if grep -qE 'fn (all_records_rebuilt_by|read_current_records)' "$src_dir/src/daemon.rs"; then
    echo 0
  else
    echo 1
  fi
}

if [[ "$profile" == 1 ]]; then
  printf '%-6s %-7s %16s %16s %16s %16s %12s\n' size verb Ir phys_ir mat_ir guard_ir allocs
  for commits in "${sizes[@]}"; do
    build_store "$commits"
    for entry in "${verbs[@]}"; do
      IFS='|' read -r label verb params <<<"$entry"
      cg="$out_dir/cg.h$commits.$label.out"
      rm -f "$cg" "$cg".*
      pid="$(start_daemon "$commits" cg "$cg")"
      query "$verb" "$params" >/dev/null
      # Dump the request's profile (written to "$cg.1") before stopping.
      callgrind_control -d "$pid" >/dev/null 2>&1
      stop_daemon "$pid"
      cg="$cg.1"
      total="$(callgrind_annotate "$cg" 2>/dev/null | awk '/PROGRAM TOTALS/ {gsub(",", "", $1); print $1}')"
      phys="$(inclusive "$cg" 'EmbeddedAletheiaSink::read_all_records_physical')"
      mat="$(inclusive "$cg" 'history_delta::materialize_in_store_order_with')"
      allocs="$(callgrind_annotate --tree=calling --threshold=100 "$cg" 2>/dev/null |
        grep -E '> .*:__rustc::__rust_alloc ' | grep -oE '\([0-9,]+x\)' | tr -d '(),x' |
        awk '{ sum += $1 } END { print sum + 0 }')"
      under="$(rebuild_under_guard)"
      if [[ "$under" == 1 ]]; then guard=$((phys + mat)); else guard=$phys; fi
      printf '%-6s %-7s %16s %16s %16s %16s %12s\n' "h$commits" "$label" "$total" "$phys" "$mat" "$guard" "$allocs"
    done
  done
fi

# Equivalence: every answer, uninstrumented, snapshot masked.
equivalence="$out_dir/equivalence.txt"
: >"$equivalence"
for commits in "${sizes[@]}"; do
  build_store "$commits"
  pid="$(start_daemon "$commits" plain)"
  for entry in "${verbs[@]}" \
    "file|file_defines|{\"repo_relative_path\":\"src/eval.rs\"}" \
    "symbol-repo|symbol_by_name|{\"name\":\"eval::matches_req\",\"repo\":\"semver\"}" \
    "symbol-none|symbol_by_name|{\"name\":\"no::such::symbol\"}"; do
    IFS='|' read -r label verb params <<<"$entry"
    {
      echo "== h$commits $label"
      query "$verb" "$params" | sed -E 's/"snapshot":"[^"]*"/"snapshot":"<masked>"/g'
      echo
    } >>"$equivalence"
  done
  stop_daemon "$pid"
done
echo "equivalence: $(sha256sum "$equivalence" | cut -d' ' -f1)  ($(wc -c <"$equivalence") bytes)"
