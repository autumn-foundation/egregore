# `eg query symbol --data-dir` read-path baselines (Ledger)

Harness: [`scripts/perf/query-symbol-callgrind.sh`](../../scripts/perf/query-symbol-callgrind.sh).
Each row replays `eg scan-history <repo> --max-commits N`, ingests the graph
into a fresh temporary `--data-dir`, then runs `eg query symbol Version
--data-dir <store>` under valgrind callgrind. Counters:

- **opens**: AletheiaDB engine opens (`AletheiaDB::with_unified_config`
  calls). Every `--data-dir` read goes through `open_read_snapshot`: a full
  private copy of the store, a WAL/index restore, a rebuild of the adapter's
  lookup indexes, then a shutdown that persists into the copy. This is the
  per-answer store round-trip counter.
- **node_reads**: `AletheiaDB::get_node` calls (physical node records read).
- **Ir**: total instructions.

The **equivalence sha256** hashes the stdout and exit code of eight
`query symbol` invocations over the same store (hits with one and several
identities, a miss, `--all-history`, `--at-head`, `--format json`). The
`--retired` fixture adds a store where `eg refresh` retired `src/display.rs`,
so the rows carrying `status: deleted` / `deletion.basis: refresh` (the
retired-node read) are covered too.

Wall-clock is not a counter here (shared vCPUs).

Workload: [dtolnay/semver](https://github.com/dtolnay/semver) at `280ebcb`,
release build with `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`, 4 vCPU
container.

```sh
git clone https://github.com/dtolnay/semver /tmp/corp/semver
git -C /tmp/corp/semver checkout 280ebcb
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/query-symbol-callgrind.sh /tmp/corp/semver --commits "50 100 200" --retired
```

## Baseline (trunk `f6c16e8`, 2026-12-10)

The plain `query symbol <name>` lane loads its records through
`load_records_selected` (one store snapshot), then loads the retired code
nodes through `load_retired_code_nodes_selected`, which opens a SECOND full
snapshot of the same store to run one small read.

| commits | records | opens | node_reads | Ir | second open (`load_retired_code_nodes_selected`, inclusive) | equivalence sha256 |
|---:|---:|---:|---:|---:|---:|---|
| 50 | 73,599 | 2 | 111,056 | 23,328,136,069 | 30.33% | `51f82206…885efc6` |
| 100 | 148,510 | 2 | 226,080 | 47,722,512,868 | 29.15% | `2d0efc7b…8919c63` |
| 200 | 293,071 | 2 | 448,704 | 95,819,564,438 | 29.53% | `852301db…d404d507` |

Retired-node fixture (`--retired`, `eg init --max-commits 30` then refresh):
3 `deleted` rows, equivalence sha256 `a1c1951d…cae235b9`.

Profile at 200 commits (inclusive Ir): engine open (`with_unified_config`,
both opens) 55.25%, records snapshot (`load_records_from_db`) 44.37%,
retired snapshot 29.53%, `read_all_records` 12.68%.

## After: one snapshot per answer (2026-12-10)

`load_records_with_retired_selected` reads the records and (for the plain
current-state lookup, not `--at`/`--as-of`) the retired code nodes from ONE
`open_read_snapshot`. `--graph` reads are unchanged (no retired read, no
store).

| commits | records | opens | node_reads | Ir | Ir delta | equivalence sha256 |
|---:|---:|---:|---:|---:|---:|---|
| 50 | 73,599 | 1 | 83,292 | 14,379,447,373 | −38.4% | `51f82206…885efc6` (same) |
| 100 | 148,510 | 1 | 169,560 | 29,346,382,921 | −38.5% | `2d0efc7b…8919c63` (same) |
| 200 | 293,071 | 1 | 336,528 | 58,783,543,440 | −38.7% | `852301db…d404d507` (same) |

Retired-node fixture: 3 `deleted` rows, equivalence sha256
`a1c1951d…cae235b9` (same). Also byte-identical before/after: `--graph`,
`--at <commit>`, `--as-of`, `--tx-as-of`, and `--repo` invocations.

The saving (~38%) is larger than the second snapshot's inclusive share on the
main thread (~30%) because each engine also runs background threads (flush,
persistence) outside that call tree. At 200 commits, background-thread Ir
(`start_thread`) went 14.61G → 7.32G and main-thread Ir 81.20G → 51.46G.
