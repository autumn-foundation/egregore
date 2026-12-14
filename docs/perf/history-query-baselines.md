# History query baselines (Ledger)

Deterministic counters for query lanes over a delta-encoded `scan-history`
corpus, recorded with `scripts/perf/history-query-callgrind.sh`. Wall-clock
is not a counter here: the containers these runs use have shared vCPUs.

## Workload

`dtolnay/semver` at `280ebcb` replayed over 100, 200 and 400 commits, plus
`dtolnay/itoa` at `9339ca9` over 50 commits and an agent-memory observation
and decision citing `Version`, concatenated into one mixed graph and
ingested (one ingest per source) into a temporary store:

| commits | stored records (graph lines) |
|---:|---:|
| 100 | 13,323 |
| 200 | 19,246 |
| 400 | 57,944 |

Lanes under callgrind: `query context Version --graph`, `query deps Version
--graph`, `query context Version --data-dir`. Counters: `Ir` (instructions),
`serialize` (calls into `GraphRecord as Serialize>::serialize`), and with
`--dhat` the bytes and blocks `context --graph` allocates. The equivalence
sha256 covers 11 lanes (context, symbol and deps across corpus modes,
who-imports, churn, lifeline, public-api, a no-match) over both `--graph`
and `--data-dir`.

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/history-query-callgrind.sh /path/to/semver --second /path/to/itoa --dhat
```

## Baseline (trunk febe8a7)

Every read rebuilds each commit's full state from the deltas
(`history_delta::materialize_indexed`), then sorts the rebuilt records into
graph-file order by their serialized line: `materialize_in_file_order`
(the `--graph` path) and `materialize_in_store_order` (the `--data-dir`
path) render every rebuilt copy to a JSON string just to use it as the
sort key. At 400 commits that is 532k serializations for 58k stored
records; in the 400-commit `context --graph` profile, `GraphRecord`
serialization is 32.5% of all instructions and the whole materialization
61.9%.

| commits | lane | Ir | serialize | dhat bytes | dhat blocks |
|---:|---|---:|---:|---:|---:|
| 100 | context.graph | 7,758,973,198 | 160,307 | 4,321,120,156 | 5,470,696 |
| 100 | deps.graph | 7,734,463,931 | 160,307 | | |
| 100 | context.store | 9,821,246,821 | 160,008 | | |
| 200 | context.graph | 14,126,561,100 | 304,868 | 7,135,953,061 | 10,255,091 |
| 200 | deps.graph | 14,570,577,023 | 304,868 | | |
| 200 | context.store | 17,714,666,870 | 304,469 | | |
| 400 | context.graph | 26,879,585,532 | 532,322 | 16,822,597,522 | 18,362,577 |
| 400 | deps.graph | 26,845,378,893 | 532,322 | | |
| 400 | context.store | 35,654,266,925 | 531,441 | | |

Equivalence sha256: 100 `c1ad16c7e15c6b0ad3aa089252fbb5029b34d949899fed52ca19352085338fd1`,
200 `4ca7344b5f76a7cfc48831e4b893cdb99ced327338430cda721abcfaeda4103c`,
400 `e5538b75b431364dc038e4d516fe15bbdaa0390b68b42d79340d9492ae4e1ea7`.

## After: sort keys from shared line pieces

Each rebuilt copy is its stored record with only `temporal` replaced, and
the compact JSON serializer writes each field independently, so a copy's
line is the stored record's line around the copy's temporal JSON.
`LineKeys` serializes each stored record once with a placeholder temporal
value and cuts the line there, serializes each distinct temporal value
once, and compares keys as the byte concatenation of their pieces, exactly
as `str::cmp` compares the full lines (a record whose line does not contain
the placeholder exactly once, or that has no temporal slot, is keyed by its
whole line). Only the small keys move while sorting; the records are then
permuted in place, each moved once. `materialize_indexed`, the chains and
every lane are unchanged.

| commits | lane | Ir | serialize | dhat bytes | dhat blocks |
|---:|---|---:|---:|---:|---:|
| 100 | context.graph | 7,758,973,198 → 5,527,712,198 (−28.8%) | 160,307 → 13,323 | 4,321,120,156 → 2,585,919,553 (−40.2%) | 5,470,696 → 4,868,241 (−11.0%) |
| 100 | deps.graph | 7,734,463,931 → 5,503,464,068 (−28.8%) | 160,307 → 13,323 | | |
| 100 | context.store | 9,821,246,821 → 7,673,244,358 (−21.9%) | 160,008 → 13,138 | | |
| 200 | context.graph | 14,126,561,100 → 10,285,638,788 (−27.2%) | 304,868 → 19,246 | 7,135,953,061 → 4,164,557,057 (−41.6%) | 10,255,091 → 9,064,809 (−11.6%) |
| 200 | deps.graph | 14,570,577,023 → 10,257,854,619 (−29.6%) | 304,868 → 19,246 | | |
| 200 | context.store | 17,714,666,870 → 13,531,637,776 (−23.6%) | 304,469 → 18,961 | | |
| 400 | context.graph | 26,879,585,532 → 20,014,548,433 (−25.5%) | 532,322 → 57,944 | 16,822,597,522 → 10,338,341,845 (−38.5%) | 18,362,577 → 16,466,499 (−10.3%) |
| 400 | deps.graph | 26,845,378,893 → 19,981,646,466 (−25.6%) | 532,322 → 57,944 | | |
| 400 | context.store | 35,654,266,925 → 29,024,771,597 (−18.6%) | 531,441 → 57,426 | | |

Serializations now equal the stored record count (one per stored record)
instead of the materialized count. Equivalence sha256 equals the baseline
at all three sizes (both `--graph` and `--data-dir`, 11 lanes each).

Profile after, 400-commit `context --graph` (inclusive Ir): JSONL load +
materialization 61.2%, of which `materialize_indexed` 22.8% (each copy is
a full `GraphRecord` clone whose temporal is then replaced) and
`sort_by_line` 27.2% (mostly comparing copies that share a long prefix);
`Liveness::new` 20.2%, `RepositoryIndex::build` 13.8%, HEAD-anchoring
12.8%. A HEAD-anchored lane still materializes every commit to then keep
HEAD's versions: the remaining cost is proportional to commits × tree, not
to the answer.
