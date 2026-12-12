#!/usr/bin/env bash
# Deterministic-counter harness for `eg ingest --adapter embedded` of plain
# `eg scan` graphs (Ledger), single-repo and multi-repo.
#
# A `scan` graph's nodes carry no temporal metadata, so the write path asks
# `read_back` whether each one is already stored. This harness measures what
# that costs as the store grows.
#
# The probe repository's graph is ingested into stores of growing size: a
# FRESH store, then a copy of a store that already holds each base
# repository (a multi-repository store). For each store size it:
#   1. ingests the probe graph under valgrind callgrind and reads
#      deterministic counters off the profile:
#        Ir          total instructions executed;
#        write_tx    AletheiaDB write transactions committed
#                    (`WriteTransaction::commit_with_timestamp` calls);
#        edge_reads  `AletheiaDB::get_edge` calls (physical edges read);
#        read_backs  `EmbeddedAletheiaSink::read_back_until` calls;
#   2. re-ingests the probe graph uninstrumented and checks the report
#      (every record `unchanged`);
#   3. exports the store with `eg export` and prints the sha256 of the export
#      with its wall-clock fields masked (`producer_started_at`, `scanned_at`,
#      `coverage_generation`, and a `valid_time` inferred from transaction
#      time), so a before/after pair proves the persisted stores are
#      byte-identical apart from when they were made.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/ingest-scan-callgrind.sh --probe <repo-dir> [<base-repo-dir>...]
#                                         [--eg <path>] [--out-dir <dir>]
#
# Reference workload (clone each, check out the pinned commit):
#   probe itoa       https://github.com/dtolnay/itoa     9339ca99a43c550b5ee36e2afe524d1c90413461
#   base  semver     https://github.com/dtolnay/semver   280ebcb
#   base  serde_json https://github.com/serde-rs/json    fb0e084
#   base  ripgrep    https://github.com/BurntSushi/ripgrep 3e85c6c
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/ingest-scan-baselines.md.
set -euo pipefail

probe=""
bases=()
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-ingest-scan-perf"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --probe) probe="$2"; shift 2 ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) bases+=("$1"); shift ;;
  esac
done
if [[ -z "$probe" ]]; then
  echo "usage: $0 --probe <repo-dir> [<base-repo-dir>...] [--eg <path>] [--out-dir <dir>]" >&2
  exit 2
fi
command -v valgrind >/dev/null || { echo "valgrind is required" >&2; exit 2; }
command -v callgrind_annotate >/dev/null || { echo "callgrind_annotate is required" >&2; exit 2; }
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

# Ingests graph "$2" into store "$3" under callgrind, tagged "$1"; prints the
# counter fields.
profiled_ingest() {
  local tag="$1" graph="$2" store="$3"
  local cg_out="$out_dir/callgrind.$tag.out"
  valgrind --tool=callgrind --callgrind-out-file="$cg_out" \
    "$eg_bin" ingest "$graph" --adapter embedded --data-dir "$store" --no-index \
    >"$out_dir/$tag.ingest.log" 2>"$out_dir/callgrind.$tag.log"
  grep -q '^failed: 0$' "$out_dir/$tag.ingest.log" \
    || { echo "ingest failed for $tag" >&2; cat "$out_dir/$tag.ingest.log" >&2; exit 1; }
  local tree="$out_dir/callgrind.$tag.tree"
  callgrind_annotate --tree=caller --inclusive=yes --threshold=100 "$cg_out" >"$tree" 2>/dev/null
  local ir write_tx edge_reads read_backs
  ir="$(grep -E '^summary:' "$cg_out" | awk '{print $2}')"
  write_tx="$(calls_into "$tree" 'WriteTransaction::commit_with_timestamp')"
  edge_reads="$(calls_into "$tree" 'AletheiaDB>::get_edge')"
  read_backs="$(calls_into "$tree" 'EmbeddedAletheiaSink::read_back_until')"
  echo "Ir=$ir write_tx=$write_tx edge_reads=$edge_reads read_backs=$read_backs"
}

# Masks the export fields that record wall-clock time rather than content.
wall_clock_mask='s/"(producer_started_at|scanned_at|coverage_generation)":"[^"]*"/"\1":"<masked>"/g; s/"valid_time":"[^"]*","valid_time_source":"inferred_from_transaction_time"/"valid_time":"<masked>","valid_time_source":"inferred_from_transaction_time"/g'

# Scans "$1" into "$out_dir/<name>.graph.jsonl" and prints that path.
scan_graph() {
  local name graph
  name="$(basename "$1")"
  graph="$out_dir/$name.graph.jsonl"
  "$eg_bin" scan "$1" --out "$graph" --no-index >"$out_dir/$name.scan.log" 2>&1
  echo "$graph"
}

probe_name="$(basename "$probe")"
probe_head="$(git -C "$probe" rev-parse --short HEAD 2>/dev/null || echo unknown)"
probe_graph="$(scan_graph "$probe")"
probe_records="$(wc -l <"$probe_graph" | tr -d ' ')"

for base in "" "${bases[@]}"; do
  if [[ -z "$base" ]]; then
    base_name="none"; base_records=0
    store="$out_dir/$probe_name.into-none.store"
    rm -rf "$store"
  else
    base_name="$(basename "$base")"
    base_graph="$(scan_graph "$base")"
    base_records="$(wc -l <"$base_graph" | tr -d ' ')"
    base_store="$out_dir/$base_name.base.store"
    rm -rf "$base_store"
    "$eg_bin" ingest "$base_graph" --adapter embedded --data-dir "$base_store" --no-index \
      >"$out_dir/$base_name.base.log" 2>&1
    grep -q '^failed: 0$' "$out_dir/$base_name.base.log" \
      || { echo "base ingest failed for $base_name" >&2; exit 1; }
    store="$out_dir/$probe_name.into-$base_name.store"
    rm -rf "$store"
    cp -r "$base_store" "$store"
  fi
  tag="$probe_name.into-$base_name"
  counters="$(profiled_ingest "$tag" "$probe_graph" "$store")"
  "$eg_bin" ingest "$probe_graph" --adapter embedded --data-dir "$store" --no-index \
    >"$out_dir/$tag.reingest.log" 2>/dev/null
  reingest="$(grep -E '^(inserted|unchanged|failed):' "$out_dir/$tag.reingest.log" | tr '\n' ' ')"
  "$eg_bin" export --data-dir "$store" --out "$out_dir/$tag.export.jsonl" >/dev/null 2>&1
  export_sha="$(sed -E "$wall_clock_mask" "$out_dir/$tag.export.jsonl" | sha256sum | cut -d' ' -f1)"
  echo "probe=$probe_name@$probe_head records=$probe_records base=$base_name base_records=$base_records $counters reingest=[${reingest% }] export_sha256=$export_sha"
done
