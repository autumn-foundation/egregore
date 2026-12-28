#!/usr/bin/env bash
# NON-PRODUCTION Prospect apparatus. usage: run.sh WORKDIR
# WORKDIR holds clones named egregore h2 toml regex jiff clap at the commits of PREREG.md.
set -euo pipefail
W=$(cd "$1" && pwd); HERE=$(cd "$(dirname "$0")" && pwd); export RUSTUP_TOOLCHAIN=1.95.0
(cd "$HERE/../.." && CARGO_TARGET_DIR="$W/target" cargo build --locked --release -p egregore-tools --example prospect_dump)
for n in h2 toml regex jiff clap egregore; do
  (cd "$W/$n" && cargo fetch -q && CARGO_TARGET_DIR="$W/ra-target" rust-analyzer scip . --output "$W/$n.scip" > "$W/$n.scip.log" 2>&1) || true
  (cd "$W" && target/release/examples/prospect_dump "$n" "$n.sym" "$n.rows")
done
cd "$W" && for s in order.py:results.json posthoc_store_only.py:posthoc.json; do
  python3 -I "$HERE/${s%%:*}" "$W/${s##*:}" egregore=egregore h2=h2 toml=toml regex=regex jiff=jiff clap=clap
done
