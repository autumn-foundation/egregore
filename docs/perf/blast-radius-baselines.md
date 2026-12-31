# `blast_radius` of a file: instruction counts (Ledger)

What the question costs `eg serve --engine`, which has the store open
([docs/cli/serve.md](../cli/serve.md#one-service---engine)).

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/blast-radius-callgrind.py <corpus-dir>
scripts/perf/blast-radius-callgrind.py <corpus-dir> --equivalence
```

The store is `d28` of [engine-baselines.md](engine-baselines.md) (three repositories with
their history, and 28 days of logs, spans, runs, posts, tasks and claims) and the newest 20
commits of this repository at `2a98492`. The head of the script says what each column counts.
Wall-clock is not a counter here.

## Baseline (2026-12-31, trunk `2a98492`)

```text
file                                             process      answer    evidence  pairs  share
semver src/lib.rs                              104476141    22430064     2409020     54  10.7%
ripgrep crates/searcher/src/searcher/mod.rs    350243009   199780029    67908267    986  34.0%
ripgrep crates/globset/src/lib.rs              362555920   278413889   103187337   1332  37.1%
egregore src/cli/mod.rs                       1610769472  1495841266  1162195620   6218  77.7%
egregore src/ir.rs                            3193638303  3025971009  1715108378  40459  56.7%
```

`Judge::evidence` ranks the possible callers. It looks for the names of the types that own the
symbols of the file (their owners) in the source of each caller and of each caller's file. For
each word of that source it searches the sorted set of owners. In `src/ir.rs` that compares two
names 20.7 million times, and nearly all words are no owner. It also splits the source into
words one decoded character at a time.

Equivalence: 1,397 answers (each file of the four repositories, 401 symbols, and handles that
name nothing), 45,891 rows with evidence, sha256
`03beec5dfd08c723e30ff39ea4ae8d30ffab0a34dfa5aa8c39f7b33c0ed154ed`. The hash depends on when the
store was built.

## After: a look at the first byte and the length before the search

`Owners` keeps, for each first byte, the lengths of the owners that begin with it. A word that
fits none is not searched for. The split into words decodes only characters that are not ASCII.
Same harness, machine and store.

| File | Pairs | `evidence`, before → after | Δ | `answer`, before → after | Δ |
|---|---:|---:|---:|---:|---:|
| semver `src/lib.rs` | 54 | 2,409,020 → 1,276,900 | −47% | 22,430,064 → 21,202,437 | −5.5% |
| ripgrep `crates/searcher/src/searcher/mod.rs` | 986 | 67,908,267 → 26,493,632 | −61% | 199,780,029 → 157,870,462 | −21.0% |
| ripgrep `crates/globset/src/lib.rs` | 1,332 | 103,187,337 → 39,873,118 | −61% | 278,413,889 → 214,229,556 | −23.1% |
| egregore `src/cli/mod.rs` | 6,218 | 1,162,195,620 → 492,380,065 | −58% | 1,495,841,266 → 823,881,393 | **−44.9%** |
| egregore `src/ir.rs` | 40,459 | 1,715,108,378 → 633,341,332 | −63% | 3,025,971,009 → 1,933,108,314 | **−36.1%** |

- It still reads the same source once for each caller and once for each file. What is left of
  `evidence` is mostly that. The cost grows with the source as before, only with less for each byte.
- Next in `src/ir.rs`: the sorts of the rows by path and name (291 million), and `place_of`, which
  copies three texts for each of 148,811 rows to sort them (208 million). 200 rows are shown.

Equivalence: the same sha256 as the baseline over the same store.
