#!/usr/bin/env bash
# Deterministic-counter harness for the tool answers of the daemon (Ledger).
#
# `eg serve` and `eg mcp` ask the daemon for each read tool. The daemon walks
# the stored edges from the handle, picks the record IDs that the answer can
# need, reads those, and renders (ADR 0024). `freshness_basis` is the smallest
# such question and runs beside every `search_code` and `store_freshness`, so
# its cost is a tax on nearly every call.
#
# For each size it:
#   1. builds one embedded store, with one ingest per source (uninstrumented,
#      reused by later runs):
#        semver `scan-history --max-commits N`, itoa, serde_json and ripgrep
#        scans, one scanned log, and agent memory: 60 failures and 60
#        observations about semver symbols (or N of each, see SIZES);
#   2. serves a private copy with `eg daemon run` under callgrind, collecting
#      only inside `handle_query`, and asks each question once, and
#      `freshness_basis` twice with no write between (`freshness`, `again`).
#      The profile is dumped, and zeroed, between questions;
#   3. prints for each question:
#        Ir         instructions of the whole request;
#        reach_ir   inclusive Ir of `EmbeddedAletheiaSink::reach` (the walk);
#        read_ir    inclusive Ir of `EmbeddedAletheiaSink::read_physical`;
#        gets       engine reads: calls to get one node or edge, or to list
#                   the edges of one node;
#        allocs     calls into the allocator;
#   4. asks a wider set of questions of an uninstrumented daemon, over that
#      store and over one with deleted, restored and retracted records, and
#      prints the sha256 of all answers (`equivalence.txt`). A before/after
#      pair with the same hash gave byte-identical answers. Use one <out-dir>
#      for both: a store built again has other scan times, and another hash.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/tool-answers-callgrind.sh <corpus-dir> [--eg <path-to-eg>]
#       [--out-dir <dir>] [--counters-only | --equivalence-only]
#   SIZES="100 200 400" overrides the history lengths. `100x960` is 100
#   commits with 960 failures and 960 observations, for the cost of memory.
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
# Recorded baselines live in docs/perf/tool-answers-baselines.md.
set -euo pipefail

corpus=""
counters=1
equivalence=1
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-tool-answers-perf"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --counters-only) equivalence=0; shift ;;
    --equivalence-only) counters=0; shift ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) corpus="$1"; shift ;;
  esac
done
if [[ -z "$corpus" ]]; then
  echo "usage: $0 <corpus-dir> [--eg <path>] [--out-dir <dir>] [--counters-only | --equivalence-only]" >&2
  exit 2
fi
for tool in valgrind callgrind_annotate callgrind_control curl python3; do
  command -v "$tool" >/dev/null || { echo "$tool is required" >&2; exit 2; }
done
eg_bin="$(cd "$(dirname "$eg_bin")" && pwd)/$(basename "$eg_bin")"
corpus="$(cd "$corpus" && pwd)"
mkdir -p "$out_dir"
out_dir="$(cd "$out_dir" && pwd)"
read -r -a sizes <<<"${SIZES:-100 200 400}"
port="${PORT:-47941}"

ingest() {
  "$eg_bin" ingest "$1" --adapter embedded --data-dir "$2" --no-index >/dev/null 2>&1
}

# One failure and one observation about the symbol "$4", the "$3"th, as "$2.$3".
write_claims() {
  local graph="$1" part="$2.$3" n="$3" id="$4"
  local common=(--agent-id "agent-$((n % 5))" --agent-kind codex --session-id "session-$((n % 12))"
    --observed-at "2026-01-01T$(printf '%02d:%02d' $((n / 60 % 24)) $((n % 60))):00Z")
  rm -f "$part.f" "$part.o"
  "$eg_bin" write failure "${common[@]}" --source-handle "f:$n" --failure-kind command_failure \
    --exit-code 1 --text "build failed, case $n" --failed-on "$id" --out "$part.f" >/dev/null
  "$eg_bin" write observation "${common[@]}" --source-handle "o:$n" --confidence 0.9 \
    --text "note $n on this symbol" --evidence-target "$id" --evidence-domain codegraph \
    --graph "$graph" --out "$part.o" >/dev/null
}

# Agent memory about the symbols of a graph: "$3" failures and observations.
write_memory() {
  local graph="$1" out="$2" count="${3:-60}" parts="$out_dir/memory.part" n=0 i id
  python3 - "$graph" "$count" >"$out_dir/memory.ids" <<'PY'
import json, sys
count = int(sys.argv[2])
ids = sorted({r["id"] for r in map(json.loads, open(sys.argv[1]))
              if r.get("record_type") == "node" and r.get("kind") == "Symbol"})
# More claims than symbols: some symbols get several.
ids = ids[:: max(1, len(ids) // count)][:count]
print("\n".join(ids[n % len(ids)] for n in range(count)))
PY
  while read -r id; do
    n=$((n + 1))
    write_claims "$graph" "$parts" "$n" "$id" &
    ((n % 4)) || wait
  done <"$out_dir/memory.ids"
  wait
  : >"$out"
  for ((i = 1; i <= n; i++)); do
    cat "$parts.$i.f" "$parts.$i.o" >>"$out"
    rm "$parts.$i.f" "$parts.$i.o"
  done
}

# Scans the repositories that every store holds, once.
scan_shared_graphs() {
  local graph
  for graph in itoa json ripgrep; do
    [[ -f "$out_dir/$graph.jsonl" ]] || "$eg_bin" scan "$corpus/$graph" --no-index \
      --out "$out_dir/$graph.jsonl" >/dev/null 2>&1
  done
}

# Builds the store for one size once; later runs reuse it.
build_store() {
  local size="$1" commits="${1%x*}" claims=60 store="$out_dir/h$1.store" graph
  [[ -f "$store.done" ]] && return 0
  [[ "$size" != *x* ]] || claims="${size#*x}"
  rm -rf "$store"
  "$eg_bin" scan-history "$corpus/semver" --max-commits "$commits" --no-index \
    --out "$out_dir/semver$commits.jsonl" >/dev/null 2>&1
  scan_shared_graphs
  # One log of 400 lines with 40 distinct errors.
  python3 - >"$out_dir/app.log" <<'PY'
words = "alpha beta gamma delta store index parse fetch".split()
for n in range(400):
    e = n % 40
    print(f"2026-01-02T{n // 60:02d}:{n % 60:02d}:00Z ERROR {words[e % 8]} {words[e // 8]} failed: code {n}")
PY
  "$eg_bin" scan-logs "$out_dir/app.log" --repo-path "$corpus/semver" \
    --out "$out_dir/log.jsonl" >/dev/null 2>&1
  write_memory "$out_dir/semver$commits.jsonl" "$out_dir/memory$size.jsonl" "$claims"
  for graph in "semver$commits" itoa json ripgrep log "memory$size"; do
    ingest "$out_dir/$graph.jsonl" "$store"
  done
  touch "$store.done"
}

# A small store with every kind of liveness: a refresh that deleted, restored
# and deleted again, a retracted observation, and an evicted repository.
build_churn_store() {
  local store="$out_dir/churn.store" tree="$out_dir/churn-tree" n
  [[ -f "$store.done" ]] && return 0
  rm -rf "$store" "$tree"
  scan_shared_graphs
  git clone -q "$corpus/semver" "$tree"
  "$eg_bin" scan-history "$tree" --max-commits 40 --no-index \
    --out "$out_dir/churn.jsonl" >/dev/null 2>&1
  write_memory "$out_dir/churn.jsonl" "$out_dir/memory-churn.jsonl"
  for graph in churn itoa json memory-churn; do ingest "$out_dir/$graph.jsonl" "$store"; done
  for n in 1 2 3; do
    mv "$tree/src/eval.rs" "$tree/eval.aside"
    "$eg_bin" refresh "$tree" --data-dir "$store" --no-history >/dev/null 2>&1
    [[ "$n" == 3 ]] || mv "$tree/eval.aside" "$tree/src/eval.rs"
    "$eg_bin" refresh "$tree" --data-dir "$store" --no-history >/dev/null 2>&1
  done
  local observation repository
  observation="$(first_id "$out_dir/memory-churn.jsonl" Observation)"
  repository="$(first_id "$out_dir/itoa.jsonl" Repository)"
  "$eg_bin" forget "$observation" --data-dir "$store" --reason "wrong" --retracted-by op-1 \
    >"$out_dir/forget.log" 2>&1 || { cat "$out_dir/forget.log" >&2; exit 1; }
  "$eg_bin" forget-repo "$repository" --data-dir "$store" --reason "offboarded" --confirm \
    >"$out_dir/forget-repo.log" 2>&1 || { cat "$out_dir/forget-repo.log" >&2; exit 1; }
  touch "$store.done"
}

first_id() {
  python3 - "$1" "$2" <<'PY'
import json, sys
print(next(r["id"] for r in map(json.loads, open(sys.argv[1])) if r.get("kind") == sys.argv[2]))
PY
}

# An ingest request with one new file of the repository that graph "$1" holds.
new_file() {
  python3 - "$1" <<'PY'
import json, sys
records = [json.loads(line) for line in open(sys.argv[1])]
file = next(r for r in records if r.get("kind") == "File")
edge = next(r for r in records if r.get("record_type") == "edge" and r.get("target") == file["id"])
added = file["id"][:-8] + "0" * 8
file = file | {"id": added, "repo_relative_path": "src/added.rs", "name": "src/added.rs"}
edge = edge | {"id": edge["id"][:-8] + "0" * 8, "target": added}
print(json.dumps({
    "request_id": "ledger", "agent_id": "ledger", "session_id": "ledger",
    "idempotency_key": "ledger", "domain": "codegraph",
    "created_at": "2026-01-01T00:00:00Z", "payload": {"records": [file, edge]}}))
PY
}

# Starts a daemon over a private copy of the store and sets `daemon_pid`.
# $1 store, $2 callgrind output file or "".
start_daemon() {
  local cg_out="$2" served="$out_dir/served" _
  if curl -s -o /dev/null "http://127.0.0.1:$port/v1/health"; then
    echo "port $port is taken; set PORT" >&2
    exit 1
  fi
  rm -rf "$served" "$served.egregore-runtime"
  cp -r "$1" "$served"
  local run=("$eg_bin" daemon run --data-dir "$served" --port "$port")
  if [[ -n "$cg_out" ]]; then
    run=(valgrind --tool=callgrind "--callgrind-out-file=$cg_out"
      '--toggle-collect=*handle_query*' "${run[@]}")
  fi
  "${run[@]}" >"$out_dir/daemon.log" 2>&1 &
  daemon_pid=$!
  for _ in $(seq 1200); do
    if [[ -f "$served.egregore-runtime/egregored.json" ]] &&
      curl -s -o /dev/null "http://127.0.0.1:$port/v1/health"; then
      token="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["token"])' \
        "$served.egregore-runtime/egregored.json")"
      return 0
    fi
    kill -0 "$daemon_pid" 2>/dev/null || break
    sleep 0.5
  done
  echo "daemon did not start; see $out_dir/daemon.log" >&2
  exit 1
}

stop_daemon() {
  kill -TERM "$daemon_pid" 2>/dev/null || true
  wait "$daemon_pid" 2>/dev/null || true
  daemon_pid=""
}
daemon_pid=""
trap '[[ -z "$daemon_pid" ]] || kill "$daemon_pid" 2>/dev/null || true' EXIT

query() {
  curl -s -H "Authorization: Bearer $token" -H 'content-type: application/json' \
    "http://127.0.0.1:$port/v1/query" \
    -d "{\"request_id\":\"ledger\",\"verb\":\"$1\",\"params\":$2,\"budget\":{\"timeout_ms\":3600000,\"max_results\":5000}}"
}

past="$(git -C "$corpus/semver" rev-parse HEAD~20)"
head="$(git -C "$corpus/semver" rev-parse HEAD)"
name='eval::matches_req'

questions=(
  'freshness|freshness_basis|{}'
  'again|freshness_basis|{}'
  "context|symbol_context|{\"name\":\"$name\"}"
  "failures|failure_history|{\"handle\":\"$name\"}"
  "radius|blast_radius|{\"handle\":\"$name\"}"
  "at|symbol_at|{\"name\":\"$name\",\"commit\":\"$past\"}"
)

if [[ "$counters" == 1 ]]; then
  printf '%-8s %-10s %15s %15s %15s %10s %10s\n' size question Ir reach_ir read_ir gets allocs
  for size in "${sizes[@]}"; do
    build_store "$size"
    cg="$out_dir/cg.h$size"
    rm -f "$cg" "$cg".*
    start_daemon "$out_dir/h$size.store" "$cg"
    # Callgrind counts calls while it does not collect, so the first dump
    # takes away those of opening the store.
    query hot_paths '{}' >/dev/null
    callgrind_control -d "$daemon_pid" >/dev/null 2>&1
    n=1
    for question in "${questions[@]}"; do
      IFS='|' read -r label verb params <<<"$question"
      query "$verb" "$params" >"$cg.$label.json"
      n=$((n + 1))
      callgrind_control -d "$daemon_pid" >/dev/null 2>&1
      mv "$cg.$n" "$cg.$label"
    done
    stop_daemon
    for question in "${questions[@]}"; do
      label="${question%%|*}"
      callgrind_annotate --inclusive=yes --threshold=100 "$cg.$label" >"$cg.$label.incl" 2>/dev/null
      python3 - "h$size" "$label" "$cg.$label.incl" "$cg.$label" <<'PY'
import re, sys
size, label, incl, profile = sys.argv[1:]
total, spent = 0, {}
for line in open(incl):
    m = re.match(r"\s*([\d,]+) \([ \d.]+%\)\s+(\S+)", line)
    if not m:
        continue
    ir = int(m[1].replace(",", ""))
    if "PROGRAM TOTALS" in line:
        total = ir
    m = re.search(r"EmbeddedAletheiaSink>?::(reach|read_physical)( |$)", line)
    if m:
        spent[m[1]] = max(spent.get(m[1], 0), ir)
# Callees carry a number and, once, a name: "cfn=(12) name", then "calls=N ...".
names, callee = {}, ""
gets = allocs = 0
for line in open(profile):
    if m := re.match(r"c?fn=\((\d+)\)(?: (.*))?", line):
        if m[2]:
            names[m[1]] = m[2]
        callee = names[m[1]]
    elif line.startswith("calls="):
        calls = int(line[6:].split()[0])
        if re.search(r"AletheiaDB>::(get_node|get_edge|get_(incoming|outgoing)_edges\w*)$"
                     r"|CurrentStorage::with_node::", callee):
            gets += calls
        elif re.search(r"__rust_alloc(_zeroed)?$", callee):
            allocs += calls
print(f"{size:<8} {label:<10} {total:>15} {spent.get('reach', 0):>15} {spent.get('read_physical', 0):>15} {gets:>10} {allocs:>10}")
PY
    done
  done
fi

if [[ "$equivalence" == 1 ]]; then
  answers="$out_dir/equivalence.txt"
  : >"$answers"
  build_churn_store
  stores=(churn)
  for size in "${sizes[@]}"; do
    build_store "$size"
    stores+=("h$size")
  done
  for store in "${stores[@]}"; do
    memory="$out_dir/memory-churn.jsonl" graph="$out_dir/churn.jsonl"
    [[ "$store" == churn ]] || {
      graph="${store#h}"
      memory="$out_dir/memory$graph.jsonl" graph="$out_dir/semver${graph%x*}.jsonl"
    }
    start_daemon "$out_dir/$store.store" ""
    asked=('freshness_basis|{}' 'inspect_store|{}' 'hot_paths|{}'
      "symbol_at|{\"name\":\"$name\",\"commit\":\"$past\"}"
      "symbol_at|{\"name\":\"$name\",\"commit\":\"$head\"}"
      "symbol_at|{\"name\":\"$name\",\"instant\":\"2023-01-01T00:00:00Z\"}"
      "blast_radius|{\"range\":\"$past..$head\"}"
      "task_evidence|{\"handle\":\"no-such-task\"}" 'freshness_basis|{}')
    for handle in "$name" Version parse::Error src/eval.rs src/lib.rs src/eval.rs:10-20 \
      itoa::Buffer::format value::Value no::such::symbol "$(first_id "$graph" Symbol)" \
      "$(first_id "$memory" Failure)" "$(first_id "$memory" Observation)"; do
      asked+=("symbol_context|{\"name\":\"$handle\"}" "failure_history|{\"handle\":\"$handle\"}"
        "blast_radius|{\"handle\":\"$handle\"}" "blast_radius|{\"handle\":\"$handle\",\"depth\":3}")
    done
    for question in "${asked[@]}"; do
      echo "== $store $question" >>"$answers"
      query "${question%%|*}" "${question#*|}" |
        sed -E 's/"snapshot_timestamp":"[^"]*"/"snapshot_timestamp":"<masked>"/g' >>"$answers"
      echo >>"$answers"
    done
    # A write through the daemon adds a file, so the next answer must name it.
    curl -s -H "Authorization: Bearer $token" -H 'content-type: application/json' \
      "http://127.0.0.1:$port/v1/records/ingest" -d "$(new_file "$out_dir/json.jsonl")" \
      >"$out_dir/ingest.json"
    grep -q '"ok":true' "$out_dir/ingest.json" || { cat "$out_dir/ingest.json" >&2; exit 1; }
    for _ in 1 2; do
      echo "== $store after a write" >>"$answers"
      query freshness_basis '{}' >>"$answers"
      echo >>"$answers"
    done
    tail -2 "$answers" | grep -q 'src/added.rs' || { echo "a write is missing" >&2; exit 1; }
    stop_daemon
  done
  echo "equivalence: $(sha256sum "$answers" | cut -d' ' -f1)  ($(grep -c '^== ' "$answers") answers, $(wc -c <"$answers") bytes)"
fi
