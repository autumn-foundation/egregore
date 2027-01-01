# Lanes that list code: instruction counts (Ledger)

What a question costs `eg query` over a store (`--data-dir`) when its rows are about nodes:
`symbols`, `complexity`, `unwrap-expect`, `debt-markers`, `public-api` and the others in
[lanes.md](../schema/lanes.md#how-a-lane-reads).

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/listing-lanes-callgrind.py <corpus-dir>
scripts/perf/listing-lanes-callgrind.py <corpus-dir> --equivalence
```

`small` is semver at `9e60e4c` with its newest 200 commits. `fleet` is `d28` of
[engine-baselines.md](engine-baselines.md): semver, ripgrep and itoa with their history, and 28 days
of logs, spans, runs, posts, tasks and claims. `large` adds the newest 20 commits of this repository
at `f88bf85`. The head of the script says what each column counts. Wall-clock is not a counter here.

| Store | Nodes, deleted ones too | Links |
|---|---:|---:|
| `small` | 1,119 | 1,030 |
| `fleet` | 19,486 | 30,584 |
| `large` | 56,431 | 201,419 |

Opening the store uses threads, so `process` can differ by 10% between two runs. Read `lane`, the
main thread, which differs by less than 0.5%, and `read` and `edges`, which are exact to 0.1%.

## Baseline (2027-01-01, trunk `f88bf85`)

```text
store  lane                process         lane         read    edges     allocs   peak
small  symbols           531243660    452893674     44665699      839     308213     59
small  complexity        332541320    256764733     44618436      839     227805     52
small  unwrap-expect     335288673    259313339     44687921      839     234153     54
small  debt-markers      334324498    258665638     44621855      839     234149     54
small  public-api        331056039    255719840     44656914      839     224018     52
fleet  symbols          6067826204   4031215735   1608334332    42954    2795748    437
fleet  complexity       5185231273   3372976358   1608304824    42954    2449234    412
fleet  unwrap-expect    5354986034   3496781876   1608360406    42954    2690655    455
fleet  debt-markers     5210410536   3470971471   1608356955    42954    2685629    448
fleet  public-api       5615069490   3376180448   1608296010    42954    2440765    425
large  symbols         53800299690  38259329305  16203387970   599320   23208080   3546
large  complexity      39623345888  27888495759  16200414531   599320   18041869   3543
large  unwrap-expect   42278914225  29567166598  16201722438   599320   21158708   3550
large  debt-markers    38566115784  29162864085  16202783002   599320   20849765   3543
large  public-api      41148156513  28041302129  16200709952   599320   17600408   3529
```

These lanes read all the code as records, the 599,320 edges of `large` too. No row of them says who
calls or uses what. In `complexity` over `large`, as a share of `process` (39.6G):

| Part | Share |
|---|---:|
| `records::named`: make the records | 40.9% |
| of it `Code::edges_to`: the edges between nodes | 23.6% |
| of that `Code::guess`: a guessed call, one for each possible target | 15.7% |
| `Store::open_with`: open the copy of the store | 19.6% |
| `RepositoryIndex::build`, twice: pass over all records to find the owner of each | 7.2% |

The edges cost again after they are made: the lane copies, indexes, scans and drops them.

## After: no record for a call or a use

A lane whose rows are about nodes reads `Selector::Nodes`: every node, and the `CONTAINS`, `DEFINES`
and `IMPORTS` edges, which say where a node is and who owns it. The store is not asked for the other
links. Same harness, machine and stores.

| Store | Lane | `lane`, Ir | `read` | `edges` | `allocs` | `peak`, MB |
|---|---|---:|---:|---:|---:|---:|
| `small` | `symbols` | 453M → 441M (−3%) | −20% | 839 → 409 | −3% | 59 → 61 |
| `small` | `complexity` | 257M → 247M (−4%) | −20% | 839 → 409 | −3% | 52 → 56 |
| `small` | `unwrap-expect` | 259M → 247M (−5%) | −20% | 839 → 409 | −3% | 54 → 56 |
| `small` | `debt-markers` | 259M → 247M (−4%) | −20% | 839 → 409 | −3% | 54 → 55 |
| `small` | `public-api` | 256M → 245M (−4%) | −20% | 839 → 409 | −3% | 52 → 56 |
| `fleet` | `symbols` | 4.0G → 3.0G (−26%) | −41% | 42,954 → 6,486 | −18% | 437 → 308 |
| `fleet` | `complexity` | 3.4G → 2.6G (−23%) | −41% | 42,954 → 6,486 | −15% | 412 → 299 |
| `fleet` | `unwrap-expect` | 3.5G → 2.7G (−24%) | −41% | 42,954 → 6,486 | −19% | 455 → 295 |
| `fleet` | `debt-markers` | 3.5G → 2.6G (−25%) | −41% | 42,954 → 6,486 | −19% | 448 → 308 |
| `fleet` | `public-api` | 3.4G → 2.6G (−23%) | −41% | 42,954 → 6,486 | −16% | 425 → 305 |
| `large` | `symbols` | 38.3G → 22.3G (−42%) | −58% | 599,320 → 54,634 | −31% | 3,546 → 1,375 |
| `large` | `complexity` | 27.9G → 16.6G (−40%) | −58% | 599,320 → 54,634 | −28% | 3,543 → 1,327 |
| `large` | `unwrap-expect` | 29.6G → 17.1G (−42%) | −58% | 599,320 → 54,634 | −36% | 3,550 → 1,294 |
| `large` | `debt-markers` | 29.2G → 16.7G (−43%) | −58% | 599,320 → 54,634 | −35% | 3,543 → 1,364 |
| `large` | `public-api` | 28.0G → 16.4G (−41%) | −58% | 599,320 → 54,634 | −31% | 3,529 → 1,363 |

- The gain grows with the links of the code, so `small` shows little: opening the store is 80% of
  `complexity` there.
- `symbols` also reads what was deleted (3.9G in `large`), which is as before.
- Sixteen lanes read this way ([lanes.md](../schema/lanes.md#how-a-lane-reads)). A test takes the
  edges of uses out of a scan and asks each of them again, but for `stale-mentions`, which a test
  over a history compares with a scan.

Equivalence: 806 questions (the sixteen lanes with `--repo`, `--at`, `--all-history`, `--path` and
more, over the three stores, one with an uncommitted edit, one without its biggest repository and an
empty one). Trunk and the change gave the same 216 MB of answers and the same exit codes, sha256
`f7c14ed6f64609bd729794bd3129129c47421b0ab1d93f203aaeff059bc6a8dc`. 450 of them have rows, and the
others are errors, such as an unknown repository. The hash depends on when the stores were built.
