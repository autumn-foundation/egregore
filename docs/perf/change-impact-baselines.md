# `query change-impact --graph` baselines (Ledger)

Harness: `scripts/perf/change-impact-callgrind.sh` (valgrind callgrind,
deterministic instruction and call counts; wall-clock is not a counter here).

## Workload

`eg query change-impact <handle> --graph G`, the "what should I inspect before
I edit this?" question, over four multi-repository scan graphs, each with the
`<graph>.idx` sidecar `eg scan` writes by default:

| graph | records | tombstones | contents |
| --- | ---: | ---: | --- |
| r1 | 1,396 | 0 | semver 280ebcb |
| r2 | 13,260 | 0 | semver + serde_json fb0e084 |
| r4 | 60,915 | 0 | itoa 9339ca9 + semver + serde_json + ripgrep 3e85c6c |
| churn | 102,892 | 1,947 | itoa + semver + serde_json, ripgrep 72a1303 (3e85c6c~300), one tombstone per ID the newer scan dropped, ripgrep 3e85c6c |
| hist | 9,657 | 0 | `scan-history` of semver, 100 commits (equivalence only) |

Handles, at the default `--depth 1` unless named otherwise:

| name | handle | why |
| --- | --- | --- |
| narrow | `identifier::Identifier::is_empty` | a method with 19 callers |
| wide | `VersionReq` | a type that is imported, implemented and constructed |
| id | `wide`'s `codegraph:` record ID | the handle `query symbol` prints |
| file | `src/parse.rs` | a file handle seeds every symbol it contains |
| hub | `convert::str` | the symbol with the most incident edges in r4 (543) |
| hub-depth3 | `convert::str --depth 3` | the widest walk |
| hub-file | `crates/core/flags/defs.rs` | the file with the most records in r4 (2,419) |
| shared | `Version` | in two repositories: `Ambiguous`, exit 1 |

Columns: `Ir` total instructions; `lines` calls into
`schema_version::read_record_line` (graph records decoded); `allocs` calls into
`__rust_alloc`; `cold load` the inclusive Ir share of
`records::load_records_from_jsonl`; `walk` the inclusive share of
`query::change_impact_context`.

## Baseline (trunk 57cc13a)

| run | graph | rc | Ir | lines | allocs | cold load | walk |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| narrow | r1 | 0 | 64,435,101 | 1,396 | 54,387 | 55.3% | 3.2% |
| wide | r1 | 0 | 64,333,507 | 1,396 | 54,392 | 55.4% | 3.3% |
| id | r1 | 0 | 65,613,641 | 1,396 | 54,394 | 54.4% | 3.2% |
| file | r1 | 0 | 66,552,145 | 1,396 | 54,430 | 53.6% | 4.0% |
| narrow | r2 | 0 | 526,531,396 | 13,260 | 458,575 | 58.9% | 4.3% |
| wide | r2 | 0 | 526,388,168 | 13,260 | 458,580 | 58.9% | 4.3% |
| id | r2 | 0 | 537,803,441 | 13,260 | 458,585 | 57.7% | 4.2% |
| file | r2 | 0 | 514,933,181 | 13,260 | 458,619 | 60.2% | 4.6% |
| narrow | r4 | 0 | 2,271,548,652 | 60,915 | 1,922,869 | 57.4% | 5.2% |
| wide | r4 | 0 | 2,271,497,896 | 60,915 | 1,922,874 | 57.4% | 5.2% |
| id | r4 | 0 | 2,343,468,340 | 60,915 | 1,922,882 | 55.6% | 5.1% |
| file | r4 | 0 | 2,274,333,460 | 60,915 | 1,922,917 | 57.3% | 5.3% |
| hub | r4 | 0 | 2,275,857,295 | 60,915 | 1,922,946 | 57.3% | 5.3% |
| hub-depth3 | r4 | 0 | 2,322,884,760 | 60,915 | 1,924,327 | 56.1% | 7.0% |
| hub-file | r4 | 0 | 2,320,987,363 | 60,915 | 1,924,308 | 56.2% | 6.9% |
| shared | r4 | 1 | 1,775,102,776 | 60,915 | 1,893,780 | 73.4% | 0.0% |
| wide | churn | 0 | 3,595,803,577 | 102,892 | 2,624,566 | 60.1% | 5.3% |

dhat over r4: `wide` 1,122,257,463 bytes in 1,951,905 blocks, `hub`
1,123,043,034 bytes in 1,951,987 blocks.

Every answer decodes every record of the graph (`lines` = record count) even
though the `.idx` sidecar is present: the lane calls the cold loader
`load_records_from_jsonl` unconditionally. Over r4 the cold load is 57.4% of
`wide`'s Ir. Most of the rest is per-record work downstream of it, which scales
with the records handed to the lane: `resolve_current_state_corpus` 13.9%,
`RepositoryIndex::build` 6.4%, `change_impact_context` 5.2%.

Equivalence: 654 answers (31 handles x 7 flag sets x {r4, churn, hist}, plus
`--repo semver` on each), 353 rc 0, 91 rc 1, 210 rc 2, each row's scan-time
`valid_time` masked. Equivalence sha256
`190f87232fae7fdd7cc21c2902c142a873b3ab4515561e7f4e3db96f75644dee`.

## After: the `Impact` sidecar closure

The lane now reads through `load_change_impact_records_from_jsonl`: the
`--depth`-hop neighbourhood it reports and the containment chain of each seed
(`Selector::Impact`), kept only when it resolves the handle.

| run | graph | rc | Ir | Δ Ir | lines | allocs | Δ allocs |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| narrow | r1 | 0 | 19,565,087 | −69.6% | 185 | 9,916 | −81.8% |
| wide | r1 | 0 | 18,127,316 | −71.8% | 140 | 8,982 | −83.5% |
| id | r1 | 0 | 17,324,084 | −73.6% | 125 | 8,483 | −84.4% |
| file | r1 | 0 | 31,991,598 | −51.9% | 266 | 15,080 | −72.3% |
| narrow | r2 | 0 | 33,140,765 | −93.7% | 458 | 16,231 | −96.5% |
| wide | r2 | 0 | 31,661,888 | −94.0% | 413 | 15,294 | −96.7% |
| id | r2 | 0 | 30,849,854 | −94.3% | 398 | 14,797 | −96.8% |
| file | r2 | 0 | 53,682,446 | −89.6% | 566 | 22,723 | −95.0% |
| narrow | r4 | 0 | 54,890,112 | −97.6% | 880 | 26,104 | −98.6% |
| wide | r4 | 0 | 53,476,185 | −97.6% | 835 | 25,168 | −98.7% |
| id | r4 | 0 | 52,609,947 | −97.8% | 820 | 24,671 | −98.7% |
| file | r4 | 0 | 83,641,651 | −96.3% | 1,026 | 34,433 | −98.2% |
| hub | r4 | 0 | 170,310,049 | −92.5% | 2,764 | 84,599 | −95.6% |
| hub-depth3 | r4 | 0 | 816,947,375 | −64.8% | 9,905 | 337,468 | −82.5% |
| hub-file | r4 | 0 | 903,538,196 | −61.1% | 10,072 | 367,319 | −80.9% |
| shared | r4 | 1 | 1,854,404,781 | +4.5% | 62,652 | 1,929,329 | +1.9% |
| wide | churn | 0 | 73,409,296 | −98.0% | 1,214 | 33,912 | −98.7% |

dhat over r4: `wide` 18,163,656 bytes in 28,375 blocks (−98.4% / −98.5%),
`hub` 65,961,123 bytes in 116,821 blocks (−94.1% / −94.0%).

What still grows with the graph is the lane's import step. No edge joins a
`use` to the symbol it names, so the read decodes every `Import` node once (60
in r1, 752 in r4). That is why `narrow` rises from 19.6M to 54.9M Ir while the
graph grows 44-fold; the cold read rose from 64M to 2,272M.

Two shapes cost more than before:

- A handle that resolves to nothing pays for the targeted read and then for the
  whole one: `shared` +4.5% Ir on r4, a name no symbol has +0.4% on r2
  (443,836,680 to 445,734,068).
- On a small graph, a neighbourhood that is most of the graph gains little or
  loses: over r1, `src/lib.rs --depth 3` goes from 71,534,010 to 68,213,615 Ir
  (−4.6%) and `src/parse.rs --depth 5` from 71,788,768 to 74,242,638 (+3.4%).

Equivalence: the same 654 answers, sha256
`190f87232fae7fdd7cc21c2902c142a873b3ab4515561e7f4e3db96f75644dee`, identical to
the baseline, and indexed == cold for the new binary.
