#!/usr/bin/env bash
# Deterministic-counter harness for the shared liveness gate (Ledger).
#
# Most `--graph` query lanes build `query::liveness::Liveness` over the whole
# record slice to answer "is this id's latest write a tombstone?". One answer
# builds it several times: `RepositoryIndex::build`, the HEAD-anchored
# `as_of::worktree_retired_code_ids`, and the lane itself each build their own.
#
# For each corpus size it:
#   1. scans the reference repositories (`eg scan`, uninstrumented) and
#      concatenates them into multi-repository graphs of growing size:
#        r1     semver
#        r2     semver + serde_json
#        r4     itoa + semver + serde_json + ripgrep
#        churn  itoa + semver + serde_json, then ripgrep 300 commits back,
#               one tombstone per record ID the newer ripgrep no longer has
#               (what a refresh appends for removed or re-keyed code), then
#               ripgrep at the pin: an append-only graph with tombstones;
#   2. runs six lanes under valgrind callgrind against every graph;
#   3. reads deterministic counters off each profile:
#        Ir        total instructions executed;
#        live_ir   inclusive instructions under `Liveness::new`;
#        builds    calls into `Liveness::new`;
#        allocs    calls into `__rust_alloc` (heap allocations);
#      and with `--dhat`, total bytes and blocks allocated (valgrind dhat)
#      for `context` over r4 and churn;
#   4. writes the answers of a wider lane set over r4 and churn, `eg validate`,
#      the dry-run ingest summary and `--data-dir` answers over an embedded
#      ingest of the churn graph to `equivalence.txt` and prints its sha256,
#      so a before/after pair proves the answers are byte-identical.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/liveness-callgrind.sh <corpus-dir> [--dhat] [--equivalence-only]
#                                      [--eg <path-to-eg>] [--out-dir <dir>]
# `--equivalence-only` skips the profiles and writes only step 4.
#
# <corpus-dir> holds the reference workload (clone once, check out the pins):
#   itoa     https://github.com/dtolnay/itoa         9339ca9
#   semver   https://github.com/dtolnay/semver       280ebcb
#   json     https://github.com/serde-rs/json        fb0e084
#   ripgrep  https://github.com/BurntSushi/ripgrep   3e85c6c
# The harness adds `<corpus-dir>/ripgrep-old`, a `git worktree` of ripgrep at
# 72a1303 (3e85c6c~300), when it is missing; the pinned checkout is untouched.
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/liveness-baselines.md.
set -euo pipefail

corpus=""
dhat=0
profile=1
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-liveness-perf"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dhat) dhat=1; shift ;;
    --equivalence-only) profile=0; shift ;;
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
command -v python3 >/dev/null || { echo "python3 is required" >&2; exit 2; }
# Absolute, because `git -C` below resolves a relative worktree path elsewhere.
corpus="$(cd "$corpus" && pwd)"
eg_bin="$(cd "$(dirname "$eg_bin")" && pwd)/$(basename "$eg_bin")"
corpus="$(cd "$corpus" && pwd)"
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

# Inclusive instructions of the function whose name ends with "$2": the
# largest of its per-file entries (callgrind_annotate lists the function once
# per source file its inlined code came from, each already inclusive).
inclusive_ir() {
  awk -v target="$2" '
    /^ *[0-9,]+ \( *[0-9.]+%\)  \*  / {
      line = $0; sub(/ \[.*$/, "", line)
      if (substr(line, length(line) - length(target) + 1) == target) {
        n = $1; gsub(",", "", n); if (n + 0 > best) { best = n + 0 }
      }
    }
    END { print best + 0 }
  ' "$1"
}

profiled() { # <label> <eg args...>
  local label="$1" cg="$out_dir/callgrind.$1.out"
  shift
  local rc=0
  valgrind --tool=callgrind --callgrind-out-file="$cg" "$eg_bin" "$@" \
    >"$out_dir/$label.out" 2>"$out_dir/$label.cg.log" || rc=$?
  callgrind_annotate --tree=caller --inclusive=yes --threshold=100 "$cg" >"$cg.tree" 2>/dev/null
  local ir live_ir builds allocs
  ir="$(grep -E '^summary:' "$cg" | awk '{print $2}')"
  live_ir="$(inclusive_ir "$cg.tree" 'query::liveness::Liveness::new')"
  builds="$(calls_into "$cg.tree" 'query::liveness::Liveness::new')"
  allocs="$(calls_into "$cg.tree" '__rustc::__rust_alloc')"
  echo "liveness $label rc=$rc Ir=$ir live_ir=$live_ir builds=$builds allocs=$allocs"
}

dhat_run() { # <label> <eg args...>
  local label="$1" dh="$out_dir/dhat.$1.json"
  shift
  valgrind --tool=dhat --dhat-out-file="$dh" "$eg_bin" "$@" \
    >/dev/null 2>"$out_dir/$label.dhat.log" || true
  local total
  total="$(grep -E 'Total: ' "$out_dir/$label.dhat.log" | head -1)"
  echo "liveness $label dhat_bytes=$(sed -E 's/.*Total: +([0-9,]+) bytes in ([0-9,]+) blocks.*/\1/' <<<"$total") dhat_blocks=$(sed -E 's/.*Total: +([0-9,]+) bytes in ([0-9,]+) blocks.*/\2/' <<<"$total")"
}

# Masks the scratch paths that `validate`/`ingest` echo.
mask_paths() { sed -e "s#$out_dir/[^\"[:space:]]*#<dir>#g"; }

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
# Every lane cold-scans the JSONL: no `<graph>.idx` sidecar (issue #447) may
# exist, or a lane would seek instead and the sizes would not compare.
rm -f "$out_dir"/*.jsonl.idx
for size in r1 r2 r4 churn; do
  echo "liveness $size records=$(wc -l <"$out_dir/$size.jsonl") tombstones=$(grep -c '"record_type":"tombstone"' "$out_dir/$size.jsonl" || true)"
done

for size in r1 r2 r4 churn; do
  [[ $profile -eq 1 ]] || break
  g="$out_dir/$size.jsonl"
  profiled "who-imports.$size" query who-imports crate::identifier --graph "$g"
  profiled "context.$size" query context Version --graph "$g"
  profiled "deps.$size" query deps Version --graph "$g"
  profiled "symbol.$size" query symbol Version --graph "$g"
  profiled "unreferenced.$size" query unreferenced --graph "$g"
  profiled "cycles.$size" query cycles --graph "$g"
done
if [[ $dhat -eq 1 && $profile -eq 1 ]]; then
  dhat_run context.r4 query context Version --graph "$out_dir/r4.jsonl"
  dhat_run context.churn query context Version --graph "$out_dir/churn.jsonl"
fi

# Equivalence: the answers, not just the counters.
eq="$out_dir/equivalence.txt"
: >"$eq"
queries=(
  "context Version"
  "context searcher::SearcherBuilder"
  "symbol Version"
  "symbol searcher::SearcherBuilder --format json"
  "symbol hyperlink::HyperlinkFormat"
  "symbol hyperlink::HyperlinkFormat --format json"
  "context hyperlink::HyperlinkFormat"
  "symbols *Error*"
  "deps Version"
  "deps searcher::SearcherBuilder"
  "who-imports crate::identifier"
  "who-imports crate::hyperlink"
  "who-constructs Version"
  "file src/lib.rs"
  "public-api"
  "unreferenced"
  "cycles"
  "debt-markers"
  "unwrap-expect"
  "change-impact Version"
  "transitive-callers parse --max-depth 2"
  "symbol definitely_not_a_symbol_ledger"
)
for graph in "$out_dir/r4.jsonl" "$out_dir/churn.jsonl"; do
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
  "$eg_bin" ingest "$graph" --adapter dry-run --no-index >"$out_dir/q.dry" 2>&1
  rc2=$?
  set -e
  { echo "== validate $(basename "$graph") rc=$rc"; mask_paths <"$out_dir/q.out"
    echo "== ingest dry-run $(basename "$graph") rc=$rc2"; mask_paths <"$out_dir/q.dry"; } >>"$eq"
done
store="$out_dir/churn.store"
rm -rf "$store"
"$eg_bin" ingest "$out_dir/churn.jsonl" --adapter embedded --data-dir "$store" --no-index >"$out_dir/q.out" 2>&1 || true
{ echo "== ingest embedded churn"; grep -E '^(succeeded|unchanged|failed):' "$out_dir/q.out"; } >>"$eq"
for q in "context searcher::SearcherBuilder" "deps searcher::SearcherBuilder" "who-imports crate::hyperlink" "symbol searcher::SearcherBuilder" "symbol hyperlink::HyperlinkFormat" "unreferenced"; do
  set +e
  # shellcheck disable=SC2086
  "$eg_bin" query $q --data-dir "$store" >"$out_dir/q.out" 2>"$out_dir/q.err"
  rc=$?
  set -e
  { echo "== query $q data-dir rc=$rc"; cat "$out_dir/q.out"; mask_paths <"$out_dir/q.err"; } >>"$eq"
done
echo "liveness equivalence sha256=$(sha256sum "$eq" | awk '{print $1}') lines=$(wc -l <"$eq")"
