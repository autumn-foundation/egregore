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

## After: read-back resolves edges through the stable-ID edge index

`EmbeddedAletheiaSink::find_edge_id_by_codegraph_id_until` now reads only the
edges listed under the ID in `edge_ids_by_record` (the index #534 added for
edge classification) instead of every stored edge.

| Base store | Ir | Δ Ir | write_tx | edge_reads | Δ edge_reads | read_backs | masked export sha256 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| none | 66,010,586 | −0.8% | 8 | 126 | 0 | 104 | `de7b7d65…` (same) |
| semver | 263,772,886 | −25.1% | 8 | 1,814 | −98.0% | 104 | `2deb9bab…` (same) |
| serde_json | 1,716,770,278 | −31.9% | 8 | 16,430 | −98.1% | 104 | `faeca95a…` (same) |
| ripgrep | 6,179,097,464 | −35.8% | 8 | 75,916 | −98.1% | 104 | `14725d12…` (same) |

The remaining `edge_reads` are two passes per call, independent of the
probe: the open-time `rebuild_lookup_indexes` scan and the bulk driver's
`build_edge_index`. Most of the remaining `Ir` (≈54% at the ripgrep row) is
AletheiaDB opening the store and re-persisting its indexes, once per call.

Wall-clock corroboration only (one uninstrumented run): ingesting the full
serde_json scan (11,862 records) into a store holding ripgrep took 80.7 s of
user CPU before and 2.1 s after.
