#!/usr/bin/env bash
# Deterministic-counter harness for the read every indexed `--graph` lane shares
# (Ledger): `graph_index::LazyGraphIndex` hydrating a closure one record line at
# a time from the graph JSONL.
#
# `eg scan` writes a `<graph>.idx` sidecar by default (issues #447, #120).
# `query symbol`, `deps`, `at`, `file`, `who-imports`, `transitive-callers`,
# `transitive-callees`, `tests` and `change-impact` use it to read only the lines
# their answer needs. This measures what reading those lines costs.
#
# For each corpus size it:
#   1. scans the reference repositories (`eg scan`, uninstrumented) and
#      concatenates them into multi-repository graphs of growing size:
#        r1     semver
#        r2     semver + serde_json
#        r4     itoa + semver + serde_json + ripgrep
#        churn  itoa + semver + serde_json, then ripgrep 300 commits back,
#               one tombstone per record ID the newer ripgrep no longer has,
#               then ripgrep at the pin (tombstoned, revived and re-versioned
#               records in one append-only graph)
#        hist   a `scan-history` of semver (100 commits), equivalence only:
#               history graphs never take the indexed read
#      and builds each graph's sidecar index with `eg index`;
#   2. runs one query of every indexed lane on r1, r2 and r4;
#   3. reads deterministic counters off each run:
#        Ir      total instructions executed (callgrind);
#        lines   calls into `read_record_line` (graph records decoded);
#        read    inclusive Ir share of `FileView::read_record` (line read +
#                decode; `read_record_in_file` is inlined into it);
#        memset  self Ir share of the C library's memset;
#        allocs, reallocs  calls into the global allocator (callgrind). The
#                binary links jemalloc (ADR 0022), which dhat cannot see;
#        preads, pread_bytes  positional reads of the graph file (strace);
#        idx_preads, idx_bytes  the same for the `<graph>.idx` file (strace);
#        lookups  posting-list lookups in the index tables (callgrind, calls
#                into `FileView::postings`, which `FileTable::lookup` is
#                inlined into);
#        lookup   inclusive Ir share of those lookups;
#   4. writes every answer of a wide handle set through all the lanes over r4,
#      churn and hist, each read twice: through the sidecar index and by a path
#      that has no index beside it (the cold scan). `equivalence.txt` holds the indexed
#      answers and `cold-equivalence.txt` the cold ones; the script fails if
#      they differ, and prints the sha256 of `equivalence.txt` so a
#      before/after pair of binaries proves the answers are byte-identical.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/indexed-read-callgrind.sh <corpus-dir>
#       [--counters-only | --equivalence-only] [--eg <path-to-eg>] [--out-dir <dir>]
#
# <corpus-dir> holds the reference workload (clone once, check out the pins):
#   itoa     https://github.com/dtolnay/itoa         9339ca9
#   semver   https://github.com/dtolnay/semver       280ebcb
#   json     https://github.com/serde-rs/json        fb0e084
#   ripgrep  https://github.com/BurntSushi/ripgrep   3e85c6c
# The script adds a `ripgrep-old` worktree at 72a1303 for the churn graph.
# Pass the same --out-dir to both binaries of a before/after pair: the scans
# are reused, so the two runs read the same graphs.
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/indexed-read-baselines.md.
set -euo pipefail

corpus=""
counters_only=0
equivalence_only=0
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-indexed-read-perf"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --counters-only) counters_only=1; shift ;;
    --equivalence-only) equivalence_only=1; shift ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$(realpath -m "$2")"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) corpus="$1"; shift ;;
  esac
done
if [[ -z "$corpus" ]]; then
  echo "usage: $0 <corpus-dir> [--counters-only | --equivalence-only] [--eg <path>] [--out-dir <dir>]" >&2
  exit 2
fi
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
command -v strace >/dev/null || { echo "strace is required" >&2; exit 2; }
command -v callgrind_annotate >/dev/null || { echo "callgrind_annotate is required" >&2; exit 2; }
# Absolute, because `git -C` below resolves a relative worktree path elsewhere.
corpus="$(cd "$corpus" && pwd)"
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

# Largest Ir share of a function whose name ends with "$2" in the flat
# profile "$1" (inclusive or self, whichever the profile lists).
pct_of() {
  awk -v target="$2" '
    /^ *[0-9,]+ \( *[0-9.]+%\)  / {
      line = $0; sub(/ \[.*$/, "", line)
      if (substr(line, length(line) - length(target) + 1) == target) {
        match($0, /\( *[0-9.]+%\)/); p = substr($0, RSTART + 1, RLENGTH - 3); gsub(" ", "", p)
        if (p + 0 > best) best = p + 0
      }
    }
    END { printf "%.1f%%", best + 0 }
  ' "$1"
}

measured() { # <label> <graph> <query args...>
  local label="$1" graph="$2" rc=0
  local cg="$out_dir/callgrind.$1.out"
  shift 2
  valgrind --tool=callgrind --callgrind-out-file="$cg" "$eg_bin" query "$@" --graph "$graph" \
    >"$out_dir/$label.out" 2>"$out_dir/$label.cg.log" || rc=$?
  callgrind_annotate --tree=caller --inclusive=yes --threshold=100 "$cg" >"$cg.tree" 2>/dev/null
  callgrind_annotate --inclusive=yes --threshold=100 "$cg" >"$cg.flat" 2>/dev/null
  callgrind_annotate --threshold=100 "$cg" >"$cg.self" 2>/dev/null
  strace -f -y -e trace=pread64 -o "$out_dir/$label.strace" \
    "$eg_bin" query "$@" --graph "$graph" >/dev/null 2>&1 || true
  local ir lines allocs preads idx_preads lookups lookup_ir
  ir="$(awk '/^summary:/ { print $2 }' "$cg")"
  lines="$(calls_into "$cg.tree" 'schema_version::read_record_line')"
  allocs="allocs=$(($(calls_into "$cg.tree" '::__rust_alloc') + $(calls_into "$cg.tree" '::__rust_alloc_zeroed')))"
  allocs="$allocs reallocs=$(calls_into "$cg.tree" '::__rust_realloc')"
  preads="$(awk '/\.jsonl>/ { n++; bytes += $NF } END { printf "preads=%d pread_bytes=%d", n, bytes }' "$out_dir/$label.strace")"
  # `<file>.jsonl.idx` never matches the graph pattern above, nor the reverse.
  idx_preads="$(awk '/\.jsonl\.idx>/ { n++; bytes += $NF } END { printf "idx_preads=%d idx_bytes=%d", n, bytes }' "$out_dir/$label.strace")"
  lookups="$(calls_into "$cg.tree" 'graph_index::IndexView>::postings')"
  lookup_ir="$(pct_of "$cg.flat" 'graph_index::IndexView>::postings')"
  echo "indexed-read $label rc=$rc Ir=$ir lines=$lines read=$(pct_of "$cg.flat" 'graph_index::FileView::read_record') memset=$(pct_of "$cg.self" 'memset_avx2_unaligned_erms') $allocs $preads $idx_preads lookups=$lookups lookup=$lookup_ir"
}

old_pin=72a130323813d0486861403a8aaf9b778276e6e5
if [[ ! -d "$corpus/ripgrep-old" ]]; then
  git -C "$corpus/ripgrep" worktree add --detach "$corpus/ripgrep-old" "$old_pin" >/dev/null
fi
for repo in itoa semver json ripgrep ripgrep-old; do
  [[ -f "$out_dir/$repo.graph.jsonl" ]] \
    || "$eg_bin" scan "$corpus/$repo" --out "$out_dir/$repo.graph.jsonl" --no-index >"$out_dir/$repo.scan.log" 2>&1
done
cat "$out_dir/semver.graph.jsonl" >"$out_dir/r1.jsonl"
cat "$out_dir/semver.graph.jsonl" "$out_dir/json.graph.jsonl" >"$out_dir/r2.jsonl"
cat "$out_dir/itoa.graph.jsonl" "$out_dir/semver.graph.jsonl" "$out_dir/json.graph.jsonl" \
  "$out_dir/ripgrep.graph.jsonl" >"$out_dir/r4.jsonl"
# One tombstone per record ID the old ripgrep scan has and the new one does
# not, in sorted ID order, between the two scans.
python3 -I - "$out_dir/ripgrep-old.graph.jsonl" "$out_dir/ripgrep.graph.jsonl" \
  >"$out_dir/tombstones.jsonl" <<'PY'
import hashlib, json, sys
def ids(path):
    out = set()
    with open(path, encoding="utf-8") as f:
        for line in f:
            if line.strip():
                out.add(json.loads(line)["id"])
    return out
old, new = ids(sys.argv[1]), ids(sys.argv[2])
for gone in sorted(old - new):
    prefix = gone.split(":")[0] + ":" + gone.split(":")[1]
    digest = hashlib.sha256(("tombstone\0" + gone).encode()).hexdigest()
    print(json.dumps({
        "record_type": "tombstone",
        "id": f"{prefix}:{digest}",
        "schema_version": 12,
        "deleted_id": gone,
        "summary": "Removed by refresh",
    }, separators=(",", ":")))
PY
cat "$out_dir/itoa.graph.jsonl" "$out_dir/semver.graph.jsonl" "$out_dir/json.graph.jsonl" \
  "$out_dir/ripgrep-old.graph.jsonl" "$out_dir/tombstones.jsonl" \
  "$out_dir/ripgrep.graph.jsonl" >"$out_dir/churn.jsonl"
if [[ ! -f "$out_dir/hist.jsonl" ]]; then
  "$eg_bin" scan-history "$corpus/semver" --max-commits 100 --out "$out_dir/hist.jsonl" >"$out_dir/hist.log" 2>&1
fi
# Every graph carries the sidecar index `eg scan` writes by default.
for size in r1 r2 r4 churn hist; do
  "$eg_bin" index "$out_dir/$size.jsonl" >"$out_dir/$size.index.log" 2>&1
  echo "indexed-read $size records=$(wc -l <"$out_dir/$size.jsonl") tombstones=$(grep -c '"record_type":"tombstone"' "$out_dir/$size.jsonl" || true)"
done

narrow="identifier::Identifier::is_empty"
wide="VersionReq"
file="src/parse.rs"
first_id() { # <graph> <fixed string>: the ID of the first node line holding it
  awk -v want="$2" 'index($0, want) && match($0, /"id":"codegraph:[^"]*"/) {
    print substr($0, RSTART + 6, RLENGTH - 7); exit }' "$1"
}
grep -F "\"name\":\"$wide\"" "$out_dir/r1.jsonl" >"$out_dir/wide.txt"
wide_id="$(first_id "$out_dir/wide.txt" '"kind":"Symbol"')"
import_id="$(first_id "$out_dir/r4.jsonl" '"kind":"Import"')"
[[ -n "$wide_id" && -n "$import_id" ]] || { echo "an anchor ID is missing" >&2; exit 1; }

if [[ $equivalence_only -eq 0 ]]; then
  # One background job a size: every counter is independent of machine load.
  for size in r1 r2 r4; do
    {
      graph="$out_dir/$size.jsonl"
      measured "symbol.$size" "$graph" symbol "$wide"
      measured "deps.$size" "$graph" deps "$narrow"
      measured "at.$size" "$graph" at "$file:40"
      measured "file.$size" "$graph" file "$file"
      measured "who-imports.$size" "$graph" who-imports "std::fmt"
      measured "callers.$size" "$graph" transitive-callers "$narrow"
      measured "callees.$size" "$graph" transitive-callees "$narrow"
      measured "tests.$size" "$graph" tests "$narrow"
      measured "change-impact.$size" "$graph" change-impact "$wide"
    } >"$out_dir/$size.counters" &
  done
  # The widest read: the most-called symbol of r4, three hops out.
  measured hub-impact.r4 "$out_dir/r4.jsonl" change-impact "convert::str" --depth 3 \
    >"$out_dir/hub.counters"
  wait
  cat "$out_dir"/{r1,r2,r4,hub}.counters
fi
[[ $counters_only -eq 0 ]] || exit 0

# Equivalence: the answers, through the index and cold.
handles=(
  "$narrow"
  "$wide"
  "$wide_id"
  "$import_id"
  "convert::str"
  "Version"
  "GlobSet"
  "types::TypesBuilder::build"
  "generate_long_flag"
  "main"
  "parse"
  "definitely_not_a_symbol_ledger"
  "searcher::SearcherBuilder::invert_match"
  "escape::unescape"
  "SearchWorkerBuilder::new"
)
files=("src/parse.rs" "src/lib.rs" "crates/core/flags/defs.rs" "crates/searcher/src/searcher/mod.rs" "no/such.rs")
modules=("std::fmt" "crate::error" "serde" "no::such")
# A row's `valid_time` falls back to the scan's `scanned_at`, so two runs of
# this script (each scans afresh) differ there; mask it.
mask_time() { sed -E 's/"valid_time":"[^"]*"/"valid_time":"<t>"/g'; }
answer() { # <graph> <query args...>
  local graph="$1" rc=0 scratch="$1.answer"
  shift
  "$eg_bin" query "$@" --graph "$graph" >"$scratch.out" 2>"$scratch.err" || rc=$?
  echo "== $* $(basename "$graph") rc=$rc"
  mask_time <"$scratch.out"
  cat "$scratch.err"
}
answers() { # <graph>
  local graph="$1" lane handle path
  for handle in "${handles[@]}"; do
    for lane in symbol deps transitive-callers transitive-callees tests change-impact; do
      answer "$graph" "$lane" "$handle"
    done
    answer "$graph" deps "$handle" --all-history
    answer "$graph" symbol "$handle" --at-head
  done
  for path in "${files[@]}"; do
    answer "$graph" file "$path"
    answer "$graph" at "$path:40"
    answer "$graph" change-impact "$path"
  done
  for path in "${modules[@]}"; do
    answer "$graph" who-imports "$path"
  done
  answer "$graph" symbol "$wide" --repo semver
}
# The cold reads go through links in a directory that holds no index.
mkdir -p "$out_dir/cold"
for graph in r4 churn hist; do
  ln -sf "$out_dir/$graph.jsonl" "$out_dir/cold/$graph.jsonl"
  answers "$out_dir/$graph.jsonl" >"$out_dir/$graph.answers" &
  answers "$out_dir/cold/$graph.jsonl" >"$out_dir/$graph.cold-answers" &
done
wait
cat "$out_dir"/{r4,churn,hist}.answers >"$out_dir/equivalence.txt"
cat "$out_dir"/{r4,churn,hist}.cold-answers >"$out_dir/cold-equivalence.txt"
echo "indexed-read answers=$(grep -c '^== ' "$out_dir/equivalence.txt") ok=$(grep -c ' rc=0$' "$out_dir/equivalence.txt" || true)"
echo "indexed-read equivalence sha256 $(sha256sum "$out_dir/equivalence.txt" | cut -d' ' -f1)"
if ! cmp -s "$out_dir/equivalence.txt" "$out_dir/cold-equivalence.txt"; then
  echo "indexed-read indexed answers differ from the cold scan:" >&2
  diff "$out_dir/cold-equivalence.txt" "$out_dir/equivalence.txt" | head -40 >&2
  exit 1
fi
echo "indexed-read indexed == cold: yes"
