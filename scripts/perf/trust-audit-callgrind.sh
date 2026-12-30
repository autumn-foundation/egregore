#!/usr/bin/env bash
# Deterministic-counter harness for `eg query trust-audit --graph` (Bolt).
#
# It:
#   1. scans the reference repositories (`eg scan`, uninstrumented) into graphs
#      of rising size, so the counters show how the lane grows;
#   2. runs the lane over each under valgrind callgrind and reads:
#        Ir          total instructions executed;
#        lane        inclusive Ir under `query::trust_audit::trust_audit`;
#        per_record  `lane` divided by the records of the graph: flat when the
#                    lane is linear, growing with the graph when it is not;
#   3. prints one sha256 over the answers, so a before/after pair of binaries
#      proves they are byte-identical. A scanned graph has no violation, so the
#      answers also cover a forged copy of each (every 7th record is given an
#      agent producer, every 11th an unknown one, and every 13th record is
#      written again at the end as a tombstone's target or under a node's ID)
#      and a `scan-history` graph.
#
# Wall-clock is NOT a counter here (shared vCPUs).
#
# Usage:
#   scripts/perf/trust-audit-callgrind.sh <corpus-dir> [--large]
#       [--eg <path-to-eg>] [--out-dir <dir>]
#
# --large adds bevy_ecs (184,918 records). Callgrind needs several minutes for
# it with a binary whose lane is quadratic; the other graphs take under one.
#
# Pass the same --out-dir for a before/after pair: the scanned graphs are kept
# there, so both binaries answer over the same input.
#
# <corpus-dir> holds the reference workload (clone once, check out the pins):
#   semver    https://github.com/dtolnay/semver          280ebcb
#   json      https://github.com/serde-rs/json           fb0e084
#   ripgrep   https://github.com/BurntSushi/ripgrep      3e85c6c
#   bevy      https://github.com/bevyengine/bevy         bdeecf1  (--large)
#
# Build the binary with line tables so callgrind_annotate can attribute cost:
#   CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
#
# Recorded baselines live in docs/perf/trust-audit-baselines.md.
set -euo pipefail

corpus=""
large=0
eg_bin="target/release/eg"
out_dir="${TMPDIR:-/tmp}/eg-trust-audit-perf"
usage="usage: $0 <corpus-dir> [--large] [--eg <path>] [--out-dir <dir>]"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --large) large=1; shift ;;
    --eg) eg_bin="$2"; shift 2 ;;
    --out-dir) out_dir="$2"; shift 2 ;;
    -*) echo "unknown flag: $1" >&2; exit 2 ;;
    *) corpus="$1"; shift ;;
  esac
done
[[ -n "$corpus" ]] || { echo "$usage" >&2; exit 2; }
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

scan() { # <label> <directory under the corpus>
  [[ -f "$out_dir/$1.jsonl" ]] \
    || "$eg_bin" scan "$corpus/$2" --out "$out_dir/$1.jsonl" --no-index \
      >"$out_dir/$1.scan.log" 2>&1
}

# A copy of graph "$1" that breaks the trust rules, with records that shadow
# earlier ones by ID.
forge() {
  local forged="$out_dir/$1.forged.jsonl"
  [[ -f "$forged" ]] && return
  awk '
    NR % 7 == 0 { sub(/"producer_kind":"[a-z_]+"/, "\"producer_kind\":\"observation_writer\"") }
    NR % 11 == 0 { sub(/"producer_kind":"[a-z_]+"/, "\"producer_kind\":\"other\"") }
    { print }
    NR % 13 == 0 && /"record_type":"node"/ {
      shadow = $0
      if (NR % 2) sub(/"kind":"[A-Za-z]+"/, "\"kind\":\"Observation\"", shadow)
      else {
        match(shadow, /"id":"[^"]+"/); id = substr(shadow, RSTART + 6, RLENGTH - 7)
        match(shadow, /"schema_version":[0-9]+/); version = substr(shadow, RSTART, RLENGTH)
        match(shadow, /"producer":\{.*\}/); producer = substr(shadow, RSTART, RLENGTH - 1)
        # Half of the tombstones take the ID of the node they delete.
        own = (NR % 4) ? id : "tombstone:" NR
        shadow = "{\"record_type\":\"tombstone\",\"id\":\"" own "\"," version \
          ",\"deleted_id\":\"" id "\",\"summary\":\"forged\"," producer "}"
      }
      late[++n] = shadow
    }
    END { for (i = 1; i <= n; i++) print late[i] }
  ' "$out_dir/$1.jsonl" >"$forged"
}

profiled() { # <label>
  local label="$1" cg="$out_dir/callgrind.$1.out" rc=0 lane records
  valgrind --tool=callgrind --callgrind-out-file="$cg" "$eg_bin" \
    query trust-audit --graph "$out_dir/$label.jsonl" \
    >"$out_dir/$label.out" 2>"$out_dir/$label.cg.log" || rc=$?
  callgrind_annotate --inclusive=yes --threshold=100 "$cg" >"$cg.flat" 2>/dev/null
  lane="$(inclusive_ir "$cg.flat" 'trust_audit::trust_audit')"
  records="$(wc -l <"$out_dir/$label.jsonl")"
  echo "trust-audit $label rc=$rc records=$records" \
    "Ir=$(awk '/^summary:/ {print $2}' "$cg") lane=$lane per_record=$((lane / records))"
}

graphs=(semver json ripgrep)
for graph in "${graphs[@]}"; do scan "$graph" "$graph"; done
if ((large)); then
  scan bevy_ecs bevy/crates/bevy_ecs
  graphs+=(bevy_ecs)
fi
[[ -f "$out_dir/history.jsonl" ]] \
  || "$eg_bin" scan-history "$corpus/semver" --max-commits 60 --out "$out_dir/history.jsonl" \
    >"$out_dir/history.scan.log" 2>&1

for graph in "${graphs[@]}"; do profiled "$graph" & done
wait

# Equivalence: the answers, not just the counters.
sums="$out_dir/equivalence.txt"
: >"$sums"
for graph in semver json ripgrep history; do
  forge "$graph"
  for input in "$graph" "$graph.forged"; do
    for format in json text; do
      rc=0
      "$eg_bin" query trust-audit --format "$format" --graph "$out_dir/$input.jsonl" \
        >"$out_dir/q.out" 2>"$out_dir/q.err" || rc=$?
      echo "$input $format rc=$rc $(tail -n 1 "$out_dir/q.out" | grep -o 'counts.*' | cut -c1-200)" \
        "$(cat "$out_dir/q.out" "$out_dir/q.err" | sha256sum | cut -d' ' -f1)" >>"$sums"
    done
  done
done
echo "trust-audit equivalence answers=$(wc -l <"$sums") sha256=$(sha256sum "$sums" | cut -d' ' -f1)"
