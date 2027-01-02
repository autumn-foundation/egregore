#!/usr/bin/env bash
# Deterministic-counter harness for `eg query lock-order --graph` (Bolt).
#
# It:
#   1. scans the reference repositories (`eg scan`, uninstrumented) into graphs;
#   2. runs the lane over each under valgrind callgrind and reads:
#        Ir        total instructions executed;
#        lane      inclusive Ir under `query::lock_order::lock_order`;
#        callees   inclusive Ir under `World::callees` and, after the change,
#                  `World::called` (which functions a call may be of);
#        rewrite   inclusive Ir under `with_macros_as_calls`, 0 when inlined;
#        parses    calls into `ts_parser_parse`;
#   3. prints one sha256 over the answers of `lock-order`, `swapped-args` and
#      `who-matches` (the lanes that share the rewrite of macros) for a set of
#      flags, so a before/after pair of binaries proves they are byte-identical.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/lock-order-callgrind.sh <corpus-dir>
#       [--eg <path-to-eg>] [--out-dir <dir>]
#
# Pass the same --out-dir for a before/after pair: the scanned graphs are kept
# there, so both binaries answer over the same input.
#
# <corpus-dir> holds the reference workload (clone once, check out the pins):
#   ripgrep   https://github.com/BurntSushi/ripgrep            3e85c6c
#   tokio     https://github.com/tokio-rs/tokio                96a844a
#   bevy      https://github.com/bevyengine/bevy               bdeecf1
#   egregore  https://github.com/autumn-foundation/egregore    dae883f
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/lock-order-baselines.md.
set -euo pipefail

corpus=""
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-lock-order-perf"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) corpus="$1"; shift ;;
  esac
done
if [[ -z "$corpus" ]]; then
  echo "usage: $0 <corpus-dir> [--eg <path>] [--out-dir <dir>]" >&2
  exit 2
fi
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
command -v callgrind_annotate >/dev/null || { echo "callgrind_annotate is required" >&2; exit 2; }
corpus="$(cd "$corpus" && pwd)"
eg_bin="$(cd "$(dirname "$eg_bin")" && pwd)/$(basename "$eg_bin")"
mkdir -p "$out_dir"
out_dir="$(cd "$out_dir" && pwd)"

# Sums the largest inclusive Ir of each function whose name ends with one of
# the alternatives in the pattern "$2", read off the flat profile "$1".
inclusive_ir() {
  awk -v target="$2" '
    /^ *[0-9,]+ \( *[0-9.]+%\)  / {
      line = $0; sub(/ \[.*$/, "", line)
      if (match(line, "(" target ")$")) {
        name = substr(line, RSTART); ir = $1; gsub(",", "", ir)
        if (ir + 0 > best[name]) best[name] = ir + 0
      }
    }
    END { for (name in best) sum += best[name]; printf "%.0f", sum + 0 }
  ' "$1"
}

# Sums the call counts recorded against every caller of the function whose
# name ends with "$2" in the caller tree "$1".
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

graph_of() { # <label> <directory under the corpus>
  [[ -f "$out_dir/$1.jsonl" ]] \
    || "$eg_bin" scan "$corpus/$2" --out "$out_dir/$1.jsonl" --no-index \
      >"$out_dir/$1.scan.log" 2>&1
}

profiled() { # <label>
  local label="$1" cg="$out_dir/callgrind.$1.out" rc=0
  valgrind --tool=callgrind --callgrind-out-file="$cg" "$eg_bin" \
    query lock-order --graph "$out_dir/$label.jsonl" \
    >"$out_dir/$label.out" 2>"$out_dir/$label.cg.log" || rc=$?
  callgrind_annotate --inclusive=yes --threshold=100 "$cg" >"$cg.flat" 2>/dev/null
  callgrind_annotate --tree=caller --inclusive=yes --threshold=100 "$cg" >"$cg.tree" 2>/dev/null
  echo "lock-order $label rc=$rc records=$(wc -l <"$out_dir/$label.jsonl")" \
    "Ir=$(awk '/^summary:/ {print $2}' "$cg")" \
    "lane=$(inclusive_ir "$cg.flat" 'lock_order::lock_order')" \
    "callees=$(inclusive_ir "$cg.flat" 'World::(callees|called)')" \
    "rewrite=$(inclusive_ir "$cg.flat" 'guards::with_macros_as_calls')" \
    "parses=$(calls_into "$cg.tree" 'ts_parser_parse')"
}

graph_of ripgrep ripgrep &
graph_of tokio tokio &
graph_of bevy_ecs bevy/crates/bevy_ecs &
graph_of egregore egregore &
wait
for graph in ripgrep tokio bevy_ecs; do profiled "$graph" & done
wait

# Equivalence: the answers, not just the counters.
eq="$out_dir/equivalence"
rm -rf "$eq"
mkdir -p "$eq"
# An enum of each graph that many places tell apart, for `who-matches`.
declare -A enum_of=(
  [ripgrep]=glob::Token [tokio]=fs::open_options::Kind [bevy_ecs]=QueryOp [egregore]=ir::NodeKind
)
# A function with two parameters of one type, for `swapped-args --callee`.
declare -A callee_of=(
  [ripgrep]=replace_bytes [tokio]=set_state
  [bevy_ecs]=Tick::is_newer_than [egregore]=compare_scan_outputs
)
flag_sets=(
  "lock-order --limit 5000"
  "lock-order --limit 5000 --include-ambiguous --include-tests"
  "lock-order --limit 5000 --include-tests --edition 2021 --format text"
  "swapped-args --limit 5000 --include-tests"
  "swapped-args --limit 5000 --include-tests --include-ambiguous"
  "swapped-args --callee CALLEE --limit 5000 --include-tests --include-ambiguous"
  "who-matches ENUM --limit 5000 --include-tests"
)
answer() { # <graph> <number of the flag set>
  local rc=0 file="$eq/$1.$2" flags="${flag_sets[$2]/ENUM/${enum_of[$1]}}"
  flags="${flags/CALLEE/${callee_of[$1]}}"
  # shellcheck disable=SC2086 # word-splitting the flags is the point
  "$eg_bin" query $flags --graph "$out_dir/$1.jsonl" >"$file" 2>"$file.err" || rc=$?
  echo "== $flags $1 rc=$rc" >>"$file.err"
}
for graph in ripgrep tokio bevy_ecs egregore; do
  for i in "${!flag_sets[@]}"; do
    # Two at a time: each holds a whole graph.
    while (($(jobs -rp | wc -l) >= 2)); do wait -n; done
    answer "$graph" "$i" &
  done
done
wait
cat "$eq"/* >"$eq.txt"
echo "lock-order equivalence answers=$(find "$eq" -type f ! -name '*.err' | wc -l)" \
  "bytes=$(wc -c <"$eq.txt") sha256=$(sha256sum "$eq.txt" | cut -d' ' -f1)"
