#!/usr/bin/env bash
# Deterministic-counter harness for `eg query transitive-callees --graph`
# (Ledger).
#
# "What does X reach?" is the outbound question a reader asks before changing a
# symbol's dependencies. A plain `eg scan` graph carries a `<graph>.idx`
# sidecar index (issue #447) that the inbound mirror (`transitive-callers`),
# `tests`, `deps`, `context`, `who-imports`, `file`, `at` and `symbol` use to
# hydrate only the records their answer reads; at the baseline this lane
# decodes every record of the graph to answer about one symbol's outbound
# reach.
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
#      and builds each graph's sidecar index with `eg index`, as `eg scan`
#      does by default;
#   2. runs `query transitive-callees` under valgrind callgrind for three
#      handles (a narrow, a wide and a codegraph-ID handle) on every size, and
#      for the handle with the largest outbound reach on r4;
#   3. reads deterministic counters off each profile:
#        Ir      total instructions executed;
#        lines   calls into `read_record_line` (graph records decoded);
#        allocs  calls into `__rust_alloc` (heap allocations);
#      and with `--dhat`, total bytes and blocks allocated (valgrind dhat)
#      for the wide and hub handles over r4;
#   4. writes every answer of a wide transitive-callees handle set (names,
#      IDs, ambiguous names, bare names that miss, file paths, task-shaped
#      handles, tombstoned and revived symbols, `--max-depth` 1 / 3 / default,
#      `--at-head`, `--all-history`, `--repo`, text format) over r4 and churn,
#      each read twice: through the sidecar index and with the index removed
#      (the cold scan). `equivalence.txt` holds the indexed answers and
#      `cold-equivalence.txt` the cold ones; the script fails if they differ,
#      and prints the sha256 of `equivalence.txt` so a before/after pair of
#      binaries proves the answers are byte-identical.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/transitive-callees-callgrind.sh <corpus-dir> [--dhat]
#       [--equivalence-only] [--eg <path-to-eg>] [--out-dir <dir>]
#
# <corpus-dir> holds the reference workload (clone once, check out the pins):
#   itoa     https://github.com/dtolnay/itoa         9339ca9
#   semver   https://github.com/dtolnay/semver       280ebcb
#   json     https://github.com/serde-rs/json        fb0e084
#   ripgrep  https://github.com/BurntSushi/ripgrep   3e85c6c
# The script adds a `ripgrep-old` worktree at 72a1303 for the churn graph.
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/transitive-callees-baselines.md.
set -euo pipefail

corpus=""
dhat=0
equivalence_only=0
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-transitive-callees-perf"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dhat) dhat=1; shift ;;
    --equivalence-only) equivalence_only=1; shift ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) corpus="$1"; shift ;;
  esac
done
if [[ -z "$corpus" ]]; then
  echo "usage: $0 <corpus-dir> [--dhat] [--equivalence-only] [--eg <path>] [--out-dir <dir>]" >&2
  exit 2
fi
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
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

# Inclusive share of total Ir spent under the function whose name ends with
# "$2", read off the inclusive flat profile "$1".
inclusive_pct() {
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

profiled() { # <label> <eg args...>
  local label="$1" cg="$out_dir/callgrind.$1.out"
  shift
  local rc=0
  valgrind --tool=callgrind --callgrind-out-file="$cg" "$eg_bin" "$@" \
    >"$out_dir/$label.out" 2>"$out_dir/$label.cg.log" || rc=$?
  callgrind_annotate --tree=caller --inclusive=yes --threshold=100 "$cg" >"$cg.tree" 2>/dev/null
  callgrind_annotate --inclusive=yes --threshold=100 "$cg" >"$cg.flat" 2>/dev/null
  local ir lines allocs load_pct walk_pct
  ir="$(grep -E '^summary:' "$cg" | awk '{print $2}')"
  allocs="$(calls_into "$cg.tree" '__rustc::__rust_alloc')"
  lines="$(calls_into "$cg.tree" 'schema_version::read_record_line')"
  load_pct="$(inclusive_pct "$cg.flat" 'records::load_records_from_jsonl')"
  walk_pct="$(inclusive_pct "$cg.flat" 'transitive_callees::transitive_callees')"
  echo "transitive-callees $label rc=$rc Ir=$ir lines=$lines allocs=$allocs cold_load=$load_pct walk=$walk_pct"
}

dhat_run() { # <label> <eg args...>
  local label="$1" dh="$out_dir/dhat.$1.json"
  shift
  valgrind --tool=dhat --dhat-out-file="$dh" "$eg_bin" "$@" \
    >/dev/null 2>"$out_dir/$label.dhat.log" || true
  local total
  total="$(grep -E 'Total: ' "$out_dir/$label.dhat.log" | head -1)"
  echo "transitive-callees $label dhat_bytes=$(sed -E 's/.*Total: +([0-9,]+) bytes in ([0-9,]+) blocks.*/\1/' <<<"$total") dhat_blocks=$(sed -E 's/.*Total: +([0-9,]+) bytes in ([0-9,]+) blocks.*/\2/' <<<"$total")"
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
# Every graph carries the sidecar index `eg scan` writes by default.
for size in r1 r2 r4 churn; do
  "$eg_bin" index "$out_dir/$size.jsonl" >"$out_dir/$size.index.log" 2>&1
  echo "transitive-callees $size records=$(wc -l <"$out_dir/$size.jsonl") tombstones=$(grep -c '"record_type":"tombstone"' "$out_dir/$size.jsonl" || true)"
done

# The anchors: a narrow semver method, a semver parser that reaches most of its
# crate's parsing code, that parser by codegraph ID (the handle shape
# `query symbol` prints), and a ripgrep entry point whose outbound reach is the
# largest in r4 (the worst case for a targeted read).
narrow="identifier::Identifier::is_empty"
wide="parse::FromStr for Version::from_str"
hub="search_parallel"
wide_id="$(grep -F "\"name\":\"$wide\"" "$out_dir/r1.jsonl" | grep -F '"record_type":"node"' \
  | head -1 | sed -E 's/.*"id":"(codegraph:[^"]*)".*/\1/')"

if [[ $equivalence_only -eq 0 ]]; then
  for size in r1 r2 r4; do
    profiled "narrow.$size" query transitive-callees "$narrow" --max-depth 1 --graph "$out_dir/$size.jsonl"
    profiled "wide.$size" query transitive-callees "$wide" --graph "$out_dir/$size.jsonl"
    profiled "id.$size" query transitive-callees "$wide_id" --max-depth 1 --graph "$out_dir/$size.jsonl"
  done
  profiled hub.r4 query transitive-callees "$hub" --graph "$out_dir/r4.jsonl"
  profiled wide.churn query transitive-callees "$wide" --graph "$out_dir/churn.jsonl"
  if [[ $dhat -eq 1 ]]; then
    dhat_run hub.r4 query transitive-callees "$hub" --graph "$out_dir/r4.jsonl"
    dhat_run wide.r4 query transitive-callees "$wide" --graph "$out_dir/r4.jsonl"
  fi
fi

# Equivalence: the answers, through the index and cold.
handles=(
  "$narrow"
  "$wide"
  "$wide_id"
  "$hub"
  "generate_long_flag"
  "GlobSet::matches_candidate"
  "Comparator::parse"
  "main"
  "parse::Error::new"
  "req"
  "is_empty"
  "parse"
  "definitely_not_a_symbol_ledger"
  "crate::definitely::not_here"
  "src/lib.rs"
  "owner/repo#12"
  "tasks.jsonl:7"
  "codegraph:v12:0000000000000000000000000000000000000000000000000000000000000000"
  "codegraph:v12:nothex"
  "convert::str"
  "searcher::SearcherBuilder::invert_match"
  "escape::unescape"
  "SearchWorkerBuilder::new"
  "summary::impl<W: WriteColor> Summary<W>::new"
  "Version"
)
extra_flags=(
  ""
  "--max-depth 1"
  "--max-depth 3"
  "--at-head"
  "--all-history"
  "--format text"
)
# A row's `valid_time` falls back to the scan's `scanned_at`, so two runs of
# this script (each scans afresh) differ there; mask it.
mask_time() { sed -E 's/"valid_time":"[^"]*"/"valid_time":"<t>"/g'; }
answers() { # <out-file>
  local out="$1"
  : >"$out"
  for graph in "$out_dir/r4.jsonl" "$out_dir/churn.jsonl"; do
    for handle in "${handles[@]}"; do
      for flags in "${extra_flags[@]}"; do
        set +e
        # shellcheck disable=SC2086 # word-splitting the flags is the point
        "$eg_bin" query transitive-callees "$handle" $flags --graph "$graph" >"$out_dir/q.out" 2>"$out_dir/q.err"
        rc=$?
        set -e
        { echo "== transitive-callees '$handle' $flags $(basename "$graph") rc=$rc"; mask_time <"$out_dir/q.out"; cat "$out_dir/q.err"; } >>"$out"
      done
    done
    # `--repo` stays on the cold path; record it anyway.
    set +e
    "$eg_bin" query transitive-callees "$wide" --repo semver --graph "$graph" >"$out_dir/q.out" 2>"$out_dir/q.err"
    rc=$?
    set -e
    { echo "== transitive-callees '$wide' --repo semver $(basename "$graph") rc=$rc"; mask_time <"$out_dir/q.out"; cat "$out_dir/q.err"; } >>"$out"
  done
}
answers "$out_dir/equivalence.txt"
mkdir -p "$out_dir/idx-aside"
mv "$out_dir"/r4.jsonl.idx "$out_dir"/churn.jsonl.idx "$out_dir/idx-aside/"
answers "$out_dir/cold-equivalence.txt"
mv "$out_dir"/idx-aside/*.idx "$out_dir/"
echo "transitive-callees answers=$(grep -c '^== ' "$out_dir/equivalence.txt") ok=$(grep -c ' rc=0$' "$out_dir/equivalence.txt" || true)"
echo "transitive-callees equivalence sha256 $(sha256sum "$out_dir/equivalence.txt" | cut -d' ' -f1)"
if ! cmp -s "$out_dir/equivalence.txt" "$out_dir/cold-equivalence.txt"; then
  echo "transitive-callees indexed answers differ from the cold scan:" >&2
  diff "$out_dir/cold-equivalence.txt" "$out_dir/equivalence.txt" | head -40 >&2
  exit 1
fi
echo "transitive-callees indexed == cold: yes"
