#!/usr/bin/env bash
# Deterministic-counter harness for the clone lanes over `--graph` (Bolt):
# `eg query near-clones`, `near-clones --families --rename-insensitive` and
# `eg query rename-slips`.
#
# All three re-tokenize every stored Rust body with Tree-sitter
# (`near_clones::body_tokens`, `rename_slips::aligned_tokens`), so they share
# a corpus and a harness.
#
# It:
#   1. scans the reference repositories (`eg scan`, uninstrumented) and
#      concatenates them into two multi-repository graphs:
#        r2  semver + serde_json
#        r4  itoa + semver + serde_json + ripgrep
#      plus `self`, this repository at a pinned commit;
#   2. runs the lanes under valgrind callgrind and reads deterministic
#      counters:
#        Ir      total instructions executed;
#        parse   inclusive Ir under `ts_parser_parse` (Tree-sitter);
#        tokens  inclusive Ir under the lane's tokenizer, parsing included;
#        shingles  inclusive Ir under `near_clones::shingle_set`;
#        allocs  calls into `__rust_alloc` (Rust heap allocations);
#      and with `--dhat`, bytes and blocks allocated over r4 by Tree-sitter's
#      C code. DHAT does not see the binary's Rust allocations: they go to
#      its own global allocator, not to malloc. That is what `allocs` is for;
#   3. prints one sha256 over the answers of a set of flags over r4 and
#      `self`, so a before/after pair of binaries proves they are
#      byte-identical.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/clone-lanes-callgrind.sh <corpus-dir> [--dhat]
#       [--eg <path-to-eg>] [--out-dir <dir>]
#
# Pass the same --out-dir for a before/after pair: the scanned graphs are kept
# there, so both binaries answer over the same input.
#
# <corpus-dir> holds the reference workload (clone once, check out the pins):
#   itoa      https://github.com/dtolnay/itoa                  9339ca9
#   semver    https://github.com/dtolnay/semver                280ebcb
#   json      https://github.com/serde-rs/json                 fb0e084
#   ripgrep   https://github.com/BurntSushi/ripgrep            3e85c6c
#   egregore  https://github.com/autumn-foundation/egregore    fd4f0c4
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/clone-lanes-baselines.md.
set -euo pipefail

corpus=""
dhat=0
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-clone-lanes-perf"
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
corpus="$(cd "$corpus" && pwd)"
eg_bin="$(cd "$(dirname "$eg_bin")" && pwd)/$(basename "$eg_bin")"
mkdir -p "$out_dir"
out_dir="$(cd "$out_dir" && pwd)"

# Inclusive Ir under the function whose name ends with "$2", read off the
# inclusive flat profile "$1"; 0 when it was never called (or inlined).
inclusive_ir() {
  awk -v target="$2" '
    /^ *[0-9,]+ \( *[0-9.]+%\)  / {
      line = $0; sub(/ \[.*$/, "", line)
      if (substr(line, length(line) - length(target) + 1) == target) {
        ir = $1; gsub(",", "", ir)
        if (ir + 0 > best) best = ir + 0
      }
    }
    END { printf "%.0f", best + 0 }
  ' "$1"
}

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
  callgrind_annotate --inclusive=yes --threshold=100 "$cg" >"$cg.flat" 2>/dev/null
  callgrind_annotate --tree=caller --inclusive=yes --threshold=100 "$cg" >"$cg.tree" 2>/dev/null
  local tokens
  tokens=$(( $(inclusive_ir "$cg.flat" 'near_clones::body_tokens') \
    + $(inclusive_ir "$cg.flat" 'rename_slips::aligned_tokens') ))
  echo "clone-lanes $label rc=$rc Ir=$(awk '/^summary:/ {print $2}' "$cg")" \
    "parse=$(inclusive_ir "$cg.flat" 'ts_parser_parse')" \
    "tokens=$tokens" \
    "shingles=$(inclusive_ir "$cg.flat" 'near_clones::shingle_set')" \
    "allocs=$(calls_into "$cg.tree" '__rustc::__rust_alloc')"
}

for repo in itoa semver json ripgrep egregore; do
  [[ -f "$out_dir/$repo.graph.jsonl" ]] \
    || "$eg_bin" scan "$corpus/$repo" --out "$out_dir/$repo.graph.jsonl" --no-index \
      >"$out_dir/$repo.scan.log" 2>&1
done
cat "$out_dir"/{semver,json}.graph.jsonl >"$out_dir/r2.jsonl"
cat "$out_dir"/{itoa,semver,json,ripgrep}.graph.jsonl >"$out_dir/r4.jsonl"
self="$out_dir/egregore.graph.jsonl"
for graph in r2.jsonl r4.jsonl egregore.graph.jsonl; do
  echo "clone-lanes $graph records=$(wc -l <"$out_dir/$graph")"
done

profiled near.r2 query near-clones --graph "$out_dir/r2.jsonl" &
profiled near.r4 query near-clones --graph "$out_dir/r4.jsonl" &
profiled families.r4 query near-clones --families --rename-insensitive \
  --graph "$out_dir/r4.jsonl" &
wait
profiled slips.r2 query rename-slips --graph "$out_dir/r2.jsonl" &
profiled slips.r4 query rename-slips --graph "$out_dir/r4.jsonl" &
wait
if [[ $dhat -eq 1 ]]; then
  for lane in near-clones rename-slips; do
    valgrind --tool=dhat --dhat-out-file="$out_dir/dhat.$lane.json" "$eg_bin" \
      query "$lane" --graph "$out_dir/r4.jsonl" >/dev/null 2>"$out_dir/dhat.$lane.log" || true
    grep -E 'Total: |At t-gmax: ' "$out_dir/dhat.$lane.log" \
      | sed -E "s/^==[0-9]+== +/clone-lanes $lane r4 dhat (C heap) /"
  done
fi

# Equivalence: the answers, not just the counters.
eq="$out_dir/equivalence.txt"
: >"$eq"
flag_sets=(
  "near-clones --limit 500"
  "near-clones --rename-insensitive --min-similarity 60 --limit 500"
  "near-clones --families --rename-insensitive --limit 500"
  "near-clones --min-tokens 10 --limit 500 --format text"
  "rename-slips --limit 500"
  "rename-slips --min-tokens 10 --limit 500"
  "rename-slips --limit 500 --format text"
)
for graph in "$out_dir/r4.jsonl" "$self"; do
  for flags in "${flag_sets[@]}"; do
    rc=0
    # shellcheck disable=SC2086 # word-splitting the flags is the point
    "$eg_bin" query $flags --graph "$graph" >"$out_dir/q.out" 2>"$out_dir/q.err" || rc=$?
    { echo "== $flags $(basename "$graph") rc=$rc"; cat "$out_dir/q.out" "$out_dir/q.err"; } >>"$eq"
  done
done
echo "clone-lanes equivalence bytes=$(wc -c <"$eq") sha256=$(sha256sum "$eq" | cut -d' ' -f1)"
