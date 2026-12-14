#!/usr/bin/env bash
# NON-PRODUCTION Prospect apparatus. usage: run.sh <eg-binary> <corpora-dir> <out-dir>
set -euo pipefail
EG=$1; C=$2; OUT=$3; HERE=$(cd "$(dirname "$0")" && pwd)
export RUSTUP_TOOLCHAIN=1.95.0
mkdir -p "$OUT"
for name in ${CORPORA:-regex http bytes clap}; do
  # rust-analyzer exits 1 on "Duplicate symbol" warnings while still writing the index
  (cd "$C/$name" && cargo fetch -q && s=$SECONDS && { rust-analyzer scip . --output "$OUT/$name.scip" > "$OUT/$name.scip.log" 2>&1 || true; } && echo "$name scip $((SECONDS-s)) s")
  (cd "$C/$name" && s=$SECONDS && "$EG" scan . --out "$OUT/$name.graph.jsonl" > "$OUT/$name.scan.log" 2>&1 && echo "$name scan $((SECONDS-s)) s")
  python3 -I "$HERE/assay_v2.py" "$C/$name" "$OUT/$name.graph.jsonl" "$OUT/$name.scip" "$OUT/$name.result.json" > /dev/null
done
python3 -I "$HERE/pool_v2.py" $(for n in ${CORPORA:-regex http bytes clap}; do echo "$OUT/$n.result.json"; done)
