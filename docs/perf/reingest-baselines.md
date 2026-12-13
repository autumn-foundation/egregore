# History re-ingest baselines (Ledger)

Harness: [`scripts/perf/reingest-callgrind.sh`](../../scripts/perf/reingest-callgrind.sh).
Each window N replays `eg scan-history <repo> --max-commits N` (and N+10, the
widened window), then runs three `eg ingest --adapter embedded` calls under
valgrind callgrind:

- **fresh**: the N-commit graph into an empty store;
- **reingest**: the same graph again into a copy of that store (every record
  classifies as unchanged, nothing is written);
- **widen**: the (N+10)-commit graph into a copy of the N-commit store (the
  overlap is unchanged, ten commits' worth of observations are new).

Counters:

- **Ir**: total instructions.
- **edge_reads**: calls into `EmbeddedAletheiaSink::read_edge_record_internal`,
  i.e. stored edge versions rebuilt into a `GraphRecord`.
- **clones**: calls into `GraphRecord::clone`.
- **write_tx**: calls into `WriteTransaction::commit_with_timestamp` (the
  write path; must not move for a classification-only change).

The **equivalence sha256** hashes, per store state, the ingest summary
(`succeeded` / `unchanged` / `failed`), ten query lanes across corpus modes
(`context`, `symbol`, `deps`, `who-imports`, `churn`, `lifeline`, a miss),
`eg inspect` (store path masked) and a full `eg export`, after an observation
and a decision citing a real symbol were added. `producer_started_at` is
masked in the export because `eg write` stamps the wall clock into those two
agent-memory records; every other byte is deterministic.

Wall-clock is not a counter here (shared vCPUs).

Workload: [dtolnay/semver](https://github.com/dtolnay/semver) at `280ebcb`,
release build with `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`, 4 vCPU
container.

```sh
git clone https://github.com/dtolnay/semver /tmp/corp/semver
git -C /tmp/corp/semver checkout 280ebcb
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/reingest-callgrind.sh /tmp/corp/semver --commits "25 50 100" --widen 10
```

## Baseline (trunk `f45b914`, 2026-12-13)

Edge classification (`classify_edge_with_index` in the bulk path,
`compare_edge_record` per record) asks whether ANY stored version of an
edge's stable ID reconstructs to the incoming record. It rebuilds the stored
versions in storage order until one is equal, and clones the incoming record
(`with_cleared_producer_started_at`) once per candidate on top of the
candidate's own clone. A history store keeps one physical version per commit
that observed the edge, and each incoming observation equals exactly one of
them, so classifying all k observations of one edge rebuilds ~k²/2 versions.

Scaling: from 25 to 100 commits (4.2x the records) the re-ingest grows
9.8x (19.6G → 192.3G Ir) and edge_reads 15.8x; the widened ingest 9.6x.

| commits | graph records | run | Ir | edge_reads | clones | write_tx | equivalence sha256 |
|---:|---:|---|---:|---:|---:|---:|---|
| 25 | 35,641 | fresh | 10,158,857,377 | 24,108 | 4,296 | 36 | `03502734…50343959` |
| 25 | 35,641 | reingest | 19,616,211,637 | 273,289 | 573,940 | 0 | `0f96af0c…8ea74689` |
| 25 | 50,524 | widen | 38,673,731,254 | 695,198 | 1,386,940 | 52 | `fe3445d7…f15fdd30` |
| 50 | 73,599 | fresh | 21,695,522,878 | 62,639 | 33,608 | 74 | `1e2693bd…512b2eea` |
| 50 | 73,599 | reingest | 57,632,837,371 | 1,078,188 | 2,211,904 | 0 | `e5c3c7f0…4f38f3a4` |
| 50 | 88,442 | widen | 109,487,581,344 | 2,450,534 | 4,898,484 | 89 | `0f0c89c8…27bc0fb2` |
| 100 | 148,510 | fresh | 47,390,657,640 | 222,132 | 260,284 | 149 | `7918631b…8f32be2f` |
| 100 | 148,510 | reingest | 192,274,448,293 | 4,308,710 | 8,730,460 | 0 | `910c6ee3…e5bf6b7c` |
| 100 | 162,981 | widen | 372,053,997,517 | 9,239,499 | 18,497,028 | 164 | `781ee86d…58690a1c` |

Profile, 50-commit re-ingest (inclusive Ir): bulk chunk classification
(`write_chunk_bulk_pass`) 66.5%, `read_edge_record_internal` 29.9%,
`GraphRecord::clone` 11.9%, engine open 11.0%, JSONL read + deserialize
(`read_record_line`) 9.0%.
