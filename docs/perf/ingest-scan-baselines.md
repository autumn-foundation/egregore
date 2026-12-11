# `eg ingest` of plain scan graphs into a multi-repository store

Harness: [`scripts/perf/ingest-scan-callgrind.sh`](../../scripts/perf/ingest-scan-callgrind.sh).
Counters are read off a valgrind callgrind profile, so they do not depend on
machine load. Wall-clock is not a counter here.

Workload: the `eg scan` graph of a probe repository is ingested into an
embedded store that is empty, or already holds the scan of one base
repository, as a store shared by several repositories would.

```bash
scripts/perf/ingest-scan-callgrind.sh --probe /tmp/corp/itoa \
  /tmp/corp/semver /tmp/corp/json /tmp/corp/ripgrep --eg target/release/eg
```

| Repository | Commit | Scan records |
| --- | --- | --- |
| dtolnay/itoa (probe) | 9339ca9 | 228 (104 nodes) |
| dtolnay/semver | 280ebcb | 1,396 (844 edges) |
| serde-rs/json | fb0e084 | 11,864 (8,154 edges) |
| BurntSushi/ripgrep | 3e85c6c | 47,427 (37,928 edges) |

Counters: `Ir` instructions; `write_tx` calls to
`WriteTransaction::commit_with_timestamp`; `edge_reads` calls to
`AletheiaDB::get_edge`; `read_backs` calls to
`EmbeddedAletheiaSink::read_back_until`.

## Baseline (trunk 7f6ded5)

| Base store | Ir | write_tx | edge_reads | read_backs | masked export sha256 |
| --- | ---: | ---: | ---: | ---: | --- |
| none | 66,538,968 | 8 | 126 | 104 | `de7b7d65…` |
| semver | 352,314,300 | 8 | 89,590 | 104 | `2deb9bab…` |
| serde_json | 2,519,844,828 | 8 | 864,238 | 104 | `faeca95a…` |
| ripgrep | 9,619,002,279 | 8 | 4,016,996 | 104 | `14725d12…` |

Every one of the probe's 104 non-temporal nodes is classified through
`read_back`, and `read_back` of an ID that is not a node or a tombstone
scanned every stored edge: `edge_reads` ≈ 104 × the base store's edge count.
Re-ingest of the probe reports every record `unchanged` in every row.
