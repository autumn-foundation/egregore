#!/usr/bin/env bash
# Deterministic-counter harness for `eg query unreferenced --graph` (Bolt).
#
# It:
#   1. scans the reference repositories (`eg scan`, uninstrumented) and
#      concatenates them into two multi-repository graphs:
#        r2  semver + serde_json
#        r4  itoa + semver + serde_json + ripgrep
#      plus `self`, this repository at a pinned commit;
#   2. runs the lane under valgrind callgrind and reads deterministic counters:
#        Ir      total instructions executed;
#        lane    inclusive Ir under `query::unreferenced::unreferenced_symbols`;
#        hashes  calls into `ir::stable_id`, the lane's only BLAKE3 user: it
#                recomputes marker IDs to find the repository a marker is from;
#        hash_ir inclusive Ir under `ir::stable_id`;
#        allocs  calls into `__rust_alloc` (Rust heap allocations);
#   3. prints one sha256 over the answers of a set of flags over r2, r4, `self`
#      and a `scan-history` graph of semver, so a before/after pair of binaries
#      proves they are byte-identical.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/unreferenced-callgrind.sh <corpus-dir>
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
# Recorded baselines live in docs/perf/unreferenced-baselines.md.
set -euo pipefail

corpus=""
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-unreferenced-perf"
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

profiled() { # <label> <graph>
  local label="$1" cg="$out_dir/callgrind.$1.out" rc=0
  valgrind --tool=callgrind --callgrind-out-file="$cg" "$eg_bin" \
    query unreferenced --graph "$2" >"$out_dir/$label.out" 2>"$out_dir/$label.cg.log" || rc=$?
  callgrind_annotate --inclusive=yes --threshold=100 "$cg" >"$cg.flat" 2>/dev/null
  callgrind_annotate --tree=caller --inclusive=yes --threshold=100 "$cg" >"$cg.tree" 2>/dev/null
  echo "unreferenced $label rc=$rc Ir=$(awk '/^summary:/ {print $2}' "$cg")" \
    "lane=$(inclusive_ir "$cg.flat" 'unreferenced::unreferenced_symbols')" \
    "hashes=$(calls_into "$cg.tree" 'ir::stable_id')" \
    "hash_ir=$(inclusive_ir "$cg.flat" 'ir::stable_id')" \
    "allocs=$(calls_into "$cg.tree" '__rustc::__rust_alloc')"
}

for repo in itoa semver json ripgrep egregore; do
  [[ -f "$out_dir/$repo.graph.jsonl" ]] \
    || "$eg_bin" scan "$corpus/$repo" --out "$out_dir/$repo.graph.jsonl" --no-index \
      >"$out_dir/$repo.scan.log" 2>&1
done
[[ -f "$out_dir/history.jsonl" ]] \
  || "$eg_bin" scan-history "$corpus/semver" --max-commits 60 --out "$out_dir/history.jsonl" \
    >"$out_dir/history.scan.log" 2>&1
cat "$out_dir"/{semver,json}.graph.jsonl >"$out_dir/r2.jsonl"
cat "$out_dir"/{itoa,semver,json,ripgrep}.graph.jsonl >"$out_dir/r4.jsonl"
cp "$out_dir/egregore.graph.jsonl" "$out_dir/self.jsonl"
for graph in r2 r4 self history; do
  echo "unreferenced $graph records=$(wc -l <"$out_dir/$graph.jsonl")" \
    "markers=$(grep -c '"kind":"Diagnostic"' "$out_dir/$graph.jsonl" || true)"
done

for graph in r2 r4 self; do
  profiled "$graph" "$out_dir/$graph.jsonl" &
done
wait

# Equivalence: the answers, not just the counters.
sums="$out_dir/equivalence.txt"
: >"$sums"
for graph in r2 r4 self history; do
  for flags in "" "--repo semver" "--repo ripgrep"; do
    rc=0
    # shellcheck disable=SC2086 # word-splitting the flags is the point
    "$eg_bin" query unreferenced $flags --graph "$out_dir/$graph.jsonl" \
      >"$out_dir/q.out" 2>"$out_dir/q.err" || rc=$?
    echo "$graph [$flags] rc=$rc $(cat "$out_dir/q.out" "$out_dir/q.err" | sha256sum | cut -d' ' -f1)" >>"$sums"
  done
done
echo "unreferenced equivalence answers=$(wc -l <"$sums") sha256=$(sha256sum "$sums" | cut -d' ' -f1)"
