# Graph JSONL read baselines (Ledger)

Deterministic counters for turning graph JSONL lines into `GraphRecord`s,
the first step of every `--graph` query lane, `eg validate` and `eg ingest`,
recorded with `scripts/perf/graph-read-callgrind.sh`. Wall-clock is not a
counter here: the containers these runs use have shared vCPUs.

## Workload

`eg scan` of four pinned repositories, concatenated into multi-repository
graphs of three sizes, plus a 100-commit `scan-history` replay:

| graph | repositories | records (lines) |
|---|---|---:|
| r1 | semver `280ebcb` | 1,396 |
| r2 | semver + serde_json `fb0e084` | 13,260 |
| r4 | itoa `9339ca9` + semver + serde_json + ripgrep `3e85c6c` | 60,915 |
| history | semver, 100 commits (delta-encoded) | 9,657 |

Commands under callgrind: `query who-imports crate::identifier --graph` and
`query context Version --graph` at each size, `query context Version
--graph` over the history graph, and `ingest --adapter dry-run --no-index`
of r4. No `<graph>.idx` sidecar exists, so every lane cold-scans the JSONL.
Counters: `Ir` (instructions), `lines` (calls into `read_record_line`),
`buffered` (calls into serde's `TaggedContentVisitor::visit_map`: a record
copied into a `Content` tree before it is decoded), `allocs` (calls into
`__rust_alloc`), and with `--dhat` the bytes and blocks `who-imports` over
r4 allocates. The equivalence sha256 covers 12 lanes (context, symbol across
corpus modes, symbols, deps, who-imports, file, public-api, lifeline, a
no-match) over r4 and the history graph, `eg validate` of both, the dry-run
ingest summary, and the masked `eg export` of an embedded ingest of r4.

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/graph-read-callgrind.sh /path/to/corpus --dhat
```

## Baseline (trunk 45ee9d8)

`GraphRecord` derives `Deserialize` as an internally tagged enum
(`#[serde(tag = "record_type")]`). Serde cannot pick the variant before it
has seen the tag, so it first copies every record into its private
`Content` tree and then decodes the variant's fields from that copy:
`buffered` equals `lines` in every run. In `who-imports` over r4,
`read_record_line` is 58.4% of instructions and the `Content` copy alone
(`TaggedContentVisitor::visit_map`) is 28.5%.

| run | Ir | lines | buffered | allocs |
|---|---:|---:|---:|---:|
| who-imports.r1 | 76,112,774 | 1,396 | 1,396 | 60,543 |
| who-imports.r2 | 641,319,292 | 13,260 | 13,260 | 517,484 |
| who-imports.r4 | 2,864,987,152 | 60,915 | 60,915 | 2,173,749 |
| context.r1 | 94,871,881 | 1,396 | 1,396 | 65,072 |
| context.r2 | 843,145,811 | 13,260 | 13,260 | 558,975 |
| context.r4 | 2,412,604,120 | 60,915 | 60,915 | 2,141,722 |
| context.history | 4,838,228,916 | 9,657 | 9,657 | 4,356,293 |
| ingest.r4 (dry-run) | 3,403,892,793 | 60,915 | 60,915 | 3,134,551 |

dhat, `who-imports` over r4: 1,237,553,681 bytes in 2,297,499 blocks.

`context.r4` exits 1 (`Version` is ambiguous across the four repositories);
that is its answer, identical before and after. `context.history` is
multi-threaded and its Ir moves by a few percent with thread interleaving
under load (one run read 4,610,358,775); the figure above is the value two
quiet runs agree on.

Equivalence sha256: `40aab87f15de499b19439f21b302424d825e436aea89ae69446d1a87616d8fc3`.

## After: tag-first decode (`GraphRecord::from_json_str`)

Every writer serializes the internal tag first, so `read_record_line` now
decodes through `GraphRecord::from_json_str`: it reads the first key and,
when it is `record_type`, decodes the rest of the map straight into a
per-variant field struct generated from the same field list as the enum
(`graph_record_with_field_structs!` in `src/ir.rs`). Any line that path
does not accept (tag not first, as some hand-written fixtures have it, or a
malformed record) is decoded again by the derived internally tagged
decoding, which is still `GraphRecord`'s own `Deserialize`, so what is
accepted, what is refused and every error message are unchanged. The
remaining `buffered` calls are one per `Repository` record: its
`source_snapshot.head` is a separate internally tagged enum.

| run | Ir | Δ Ir | allocs | Δ allocs | buffered |
|---|---:|---:|---:|---:|---:|
| who-imports.r1 | 66,511,600 | −12.6% | 54,552 | −9.9% | 1 |
| who-imports.r2 | 557,705,575 | −13.0% | 464,689 | −10.2% | 2 |
| who-imports.r4 | 2,511,930,767 | −12.3% | 1,951,985 | −10.2% | 4 |
| context.r1 | 85,278,655 | −10.1% | 59,081 | −9.2% | 1 |
| context.r2 | 759,774,931 | −9.9% | 506,180 | −9.4% | 2 |
| context.r4 | 2,060,426,596 | −14.6% | 1,919,958 | −10.4% | 4 |
| context.history | 4,745,194,295 | −1.9% | 4,299,907 | −1.3% | 1 |
| ingest.r4 (dry-run) | 3,051,529,745 | −10.4% | 2,912,787 | −7.1% | 4 |

dhat, `who-imports` over r4: 1,112,795,641 bytes (−10.1%) in 1,973,922
blocks (−14.1%).

The history lane barely moves: its 9,657 lines are cheap next to rebuilding
every commit's state from the deltas (`history_delta`), which is where its
time goes.

Equivalence sha256: `40aab87f15de499b19439f21b302424d825e436aea89ae69446d1a87616d8fc3`
(identical to the baseline, over the same input graphs).
