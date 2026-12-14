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

## After: skip versions whose commit cannot match (2026-12-13)

Both classifiers now check one property, the stored version's `git_commit`,
before rebuilding it (`edge_version_commit_matches`). The reconstructed
`temporal.git_commit` is exactly that property and the equality both
classifiers use keeps it, so a version from another commit can never be
equal: skipping it cannot change a verdict. The incoming record's cleared
form (`convergence_form` since #554, which for an edge only clears
the producer start time) is also computed once per record instead of once
per candidate.
`build_edge_index`, the write path and every verdict are unchanged
(`edge_classification_over_commit_versions_matches_full_reconstruction`
checks both classifiers against rebuilding every version).

| commits | run | Ir | edge_reads | clones | write_tx | equivalence |
|---:|---|---:|---:|---:|---:|---|
| 25 | fresh | 10,158,857,377 → 10,129,813,996 (−0.3%) | 24,108 → 21,960 (−8.9%) | 4,296 → 250 | 36 → 36 | identical |
| 25 | reingest | 19,616,211,637 → 11,535,957,069 (−41.2%) | 273,289 → 21,960 (−92.0%) | 573,940 → 71,282 | 0 → 0 | identical |
| 25 | widen | 38,673,731,254 → 18,300,454,577 (−52.7%) | 695,198 → 59,499 (−91.4%) | 1,386,940 → 124,024 | 52 → 52 | identical |
| 50 | fresh | 21,695,522,878 → 20,979,316,545 (−3.3%) | 62,639 → 45,835 (−26.8%) | 33,608 → 1,036 | 74 → 74 | identical |
| 50 | reingest | 57,632,837,371 → 24,219,381,218 (−58.0%) | 1,078,188 → 45,835 (−95.7%) | 2,211,904 → 147,198 | 0 → 0 | identical |
| 50 | widen | 109,487,581,344 → 33,767,982,490 (−69.2%) | 2,450,534 → 126,523 (−94.8%) | 4,898,484 → 259,222 | 89 → 89 | identical |
| 100 | fresh | 47,390,657,640 → 42,996,028,716 (−9.3%) | 222,132 → 91,990 (−58.6%) | 260,284 → 3,964 | 149 → 149 | identical |
| 100 | reingest | 192,274,448,293 → 50,653,822,663 (−73.7%) | 4,308,710 → 91,990 (−97.9%) | 8,730,460 → 297,020 | 0 → 0 | identical |
| 100 | widen | 372,053,997,517 → 69,515,364,634 (−81.3%) | 9,239,499 → 261,389 (−97.2%) | 18,497,028 → 549,360 | 164 → 164 | identical |

Scaling after: from 25 to 100 commits the re-ingest grows 4.4x (records
4.2x) and edge_reads equal the number of edge records (one rebuild per
incoming edge) at every size. "identical" means the masked equivalence
sha256 equals the baseline row above for the same commits and run.

Refresh fixture (checked by hand, not in the harness): `eg init --no-embed
--max-commits 30` on semver, delete `src/display.rs`, `eg refresh`, then
re-ingest the 25-commit history graph, built and queried once with each
binary. `query symbol display::pad` (two `deleted` rows), `--all-history`,
`context`, `deps`, `inspect` and the re-ingest summary are identical after
masking the refresh's wall-clock fields (inferred `valid_time`, and the
tombstone IDs that hash the transaction time).

Profile after, 50-commit re-ingest (inclusive Ir): JSONL read + deserialize
(`for_each_record` 50.0%, of which `read_record_line` 21.6%), engine open
28.0%, bulk chunk classification 20.4%.
