# `eg ingest` history write-path baselines (Ledger)

Harness: [`scripts/perf/ingest-callgrind.sh`](../../scripts/perf/ingest-callgrind.sh).
Each row replays `eg scan-history <repo> --max-commits N`, ingests the graph
into a fresh temporary `--data-dir` under valgrind callgrind, re-ingests it
(every record must come back `unchanged`), and hashes `eg export` of the
store. Counters:

- **write_tx**: AletheiaDB write transactions committed
  (`WriteTransaction::commit_with_timestamp` calls). The embedded store runs
  in `GroupCommit` durability (10 ms window), so every transaction a
  single-threaded ingest issues waits out a commit window: this is the
  counter that drives ingest wall-clock.
- **edge_reads**: `AletheiaDB::get_edge` calls (physical edge records read).
- **Ir**: total instructions.

Wall-clock is corroboration only (shared vCPUs), never the gate.

Workload: [dtolnay/itoa](https://github.com/dtolnay/itoa) at
`9339ca99a43c550b5ee36e2afe524d1c90413461`, release build with
`CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`, 4 vCPU container.

```sh
git clone https://github.com/dtolnay/itoa /tmp/corp/itoa
git -C /tmp/corp/itoa checkout 9339ca99a43c550b5ee36e2afe524d1c90413461
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/ingest-callgrind.sh /tmp/corp/itoa --commits "10 25 50" --wall
```

## Baseline (trunk `655a2c0`, 2026-12-08)

About 80% of a `scan-history` graph's records share their stable ID with
another record (one temporal observation per commit). The bulk driver
treated every repeated ID as order-sensitive, so those records each took
the per-record path: one write transaction and, for an edge, one full scan
of every stored edge to classify it.

| commits | records | write_tx | edge_reads | Ir | wall (s) | export sha256 |
|---:|---:|---:|---:|---:|---:|---|
| 10 | 2,683 | 2,217 | 943,421 | 2,125,104,687 | 24.5 | `bae85db4…3f327` |
| 25 | 6,673 | 5,420 | 5,955,072 | 11,517,517,446 | 59.0 | `176949b1…f833c5fd` |
| 50 | 11,792 | 9,574 | 18,592,078 | 34,207,787,692 | 108.4 | `91b2c54f…2f79` |

Profile at 10 commits: `expected_record_state` is 66.8% of instructions
(per-record edge classification scanning every stored edge, 936,353
`get_edge` calls); user CPU is 1.3 s of 24.4 s wall, the rest is
group-commit waits.

Re-ingest of every window reports `inserted: 0, unchanged: N, failed: 0`.

## After: batch same-ID observations at distinct commits

Change: the bulk driver's interference test now exempts a repeated stable
ID when every occurrence is a temporal node or edge at a distinct
`git_commit` (`independent_temporal_observation_ids` in
`src/adapters/aletheiadb.rs`). Same-commit duplicates, mixed
temporal/current occurrences and tombstone targets stay per-record.

| commits | records | write_tx | edge_reads | Ir | wall (s) | export sha256 |
|---:|---:|---:|---:|---:|---:|---|
| 10 | 2,683 | 46 (−97.9%) | 43,257 (−95.4%) | 729,811,278 (−65.7%) | 0.68 | `bae85db4…3f327` (same) |
| 25 | 6,673 | 138 (−97.5%) | 309,864 (−94.8%) | 2,088,983,620 (−81.9%) | 2.02 | `176949b1…f833c5fd` (same) |
| 50 | 11,792 | 295 (−96.9%) | 1,161,637 (−93.8%) | 4,691,467,196 (−86.3%) | 3.81 | `91b2c54f…2f79` (same) |

Scaling shape: baseline write_tx grew with records (0.81–0.83 per record)
and edge_reads grew quadratically (×19.7 for ×4.4 records); after, write_tx
is 0.017–0.025 per record and edge_reads ×26.9 over the same range comes
from the one per-ingest edge-index build plus the remaining per-record
fallbacks (same-commit CALLS duplicates and in-chunk endpoint splits).

## Longer history: fallback edge classification scans the whole store (2026-12-09)

Workload: [dtolnay/semver](https://github.com/dtolnay/semver) at
`280ebcb6edac3aa4cdc545dbff8a26c5ac4861fe` (712 commits), release build with
line tables, 4 vCPU container.

```sh
git clone https://github.com/dtolnay/semver /tmp/fx/semver
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/ingest-callgrind.sh /tmp/fx/semver --commits "50 100 150 325 400" --wall
```

Records the bulk driver still writes through the per-record fallback
(a stable ID repeated with no distinct-commit exemption) are absent from
the newest 250 commits and appear further back. Counted from the graph
JSONL with the same rule as `independent_temporal_observation_ids`:

| commits | records | edges | fallback records | fallback edges |
|---:|---:|---:|---:|---:|
| 50 | 73,599 | 45,835 | 0 | 0 |
| 150 | 221,281 | 136,627 | 0 | 0 |
| 250 | 360,599 | 223,375 | 0 | 0 |
| 325 | 433,626 | 269,969 | 114 | 76 |
| 400 | 520,525 | 322,545 | 564 | 376 |

Each fallback edge classifies itself with `compare_edge_record`, which
walks every outgoing edge of every stored node and clones each one to
read its `codegraph_id`, so the cost is fallback edges × stored edges.

### Baseline (trunk `1bb0eb2`)

| commits | records | write_tx | edge_reads | Ir | wall (s) |
|---:|---:|---:|---:|---:|---:|
| 50 | 73,599 | 76 | 63,182 | 17,804,893,880 | 5.1 |
| 100 | 148,510 | 149 | 227,000 | 39,867,509,726 | 11.1 |
| 150 | 221,281 | 222 | 585,877 | 71,178,615,824 | 18.6 |
| 400 | 520,525 | 1,085 | 485,987,893 | 1,046,461,595,657 | 166 (uninstrumented, user CPU 162 s) |

At 400 commits `bulk_fallback_write` is 67.0% of all instructions, nearly
all of it `expected_record_state` → `compare_edge_record`. Uninstrumented
wall-clock over five windows (5 / 18 / 38 / 70 / 166 s for 74k / 221k /
361k / 434k / 521k records) bends upward exactly where fallback edges
appear. The 400-commit callgrind run reported 2 records failed with a
group-commit timeout (valgrind's slowdown outlasts the commit window); the
counters above are from that run.
