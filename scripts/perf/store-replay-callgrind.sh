#!/usr/bin/env bash
# Deterministic-counter harness for the history replay into the new store
# (`Extractor::replay` of src/engine/extract.rs, docs/schema/extractor.md).
#
# Runs the `engine_replay` example over the newest N commits of a repository under
# valgrind callgrind and prints the instructions of the whole process, of
# `Extractor::write_commit` (all that a commit costs after its files are read)
# and of the parts of it. Then one run without valgrind prints a digest of what
# the store holds after each commit, so a before/after pair can prove that both
# wrote the same history. Wall-clock time is NOT measured.
#
# Usage:
#   scripts/perf/store-replay-callgrind.sh <repo-dir> <newest>
#       [--replay <path-to-example>] [--out-dir <dir>]
#
# The repository needs all blobs of those commits: no `--filter` clone.
# Two runs of one binary differ by up to about 0.2%, because the maps of the
# extractor have random keys and the database has threads.
#
# Build the example with line tables:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only \
#     cargo build --release --example engine_replay
#
# Recorded baselines live in docs/perf/store-replay-baselines.md.
set -euo pipefail

repo=""
newest=""
replay="target/release/examples/engine_replay"
out_dir="${TMPDIR:-/tmp}/eg-store-replay-perf"
usage="usage: $0 <repo-dir> <newest> [--replay <path>] [--out-dir <dir>]"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --replay) replay="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) if [[ -z "$repo" ]]; then repo="$1"; else newest="$1"; fi; shift ;;
  esac
done
[[ -n "$repo" && -n "$newest" ]] || { echo "$usage" >&2; exit 2; }
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
mkdir -p "$out_dir"
name="$(basename "$repo").$newest"
head_sha="$(git -C "$repo" rev-parse HEAD)"

cg_out="$out_dir/callgrind.$name.out"
valgrind --tool=callgrind --callgrind-out-file="$cg_out" \
  "$replay" "$repo" "$newest" >"$out_dir/callgrind.$name.log" 2>&1
ir="$(awk '/^summary:/ {print $2}' "$cg_out")"
echo "callgrind repo=$name head=$head_sha Ir=$ir"

callgrind_annotate --inclusive=yes --threshold=100 "$cg_out" 2>/dev/null \
  >"$out_dir/annotate.$name.txt"
for fn in \
  'aletheia_egregore::engine::extract::Extractor::write_commit' \
  'aletheia_egregore::engine::extract::wants::Tree::new' \
  'aletheia_egregore::engine::extract::wants::Tree::file' \
  'aletheia_egregore::engine::extract::wants::Tree::shared' \
  'aletheia_egregore::engine::extract::write::Write::file' \
  'aletheia_egregore::engine::extract::write::apply_all'; do
  awk -v fn="$fn" -v total="$ir" '
    { line = $0; sub(/ \[[^][]*\]$/, "", line) }
    /^ *[0-9,]+ \(/ && substr(line, length(line) - length(fn)) == ":" fn {
      cost = $1; gsub(",", "", cost); if (cost + 0 > most) most = cost + 0
    }
    END { printf "  %-58s Ir=%.0f share=%.2f%%\n", fn, most, 100 * most / total }
  ' "$out_dir/annotate.$name.txt"
done

"$replay" "$repo" "$newest" --digest
