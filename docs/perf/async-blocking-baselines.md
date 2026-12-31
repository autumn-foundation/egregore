# `query async-blocking` baselines (Bolt)

Deterministic counters for `eg query async-blocking --graph`, recorded with
`scripts/perf/async-blocking-callgrind.sh`. Wall-clock is not a counter here:
the containers these runs use have shared vCPUs.

## Workload

`eg scan` graphs of ripgrep `3e85c6c`, bevy_ecs of bevy `bdeecf1` and tokio
`96a844a`, with the default flags of the lane. The answers also cover this
repository at `3f5afb4`.

`lane` is the inclusive cost of `query::async_blocking::async_blocking`; most
of the rest is the read of the graph. `declared` asks whether a function
declares a type that has the name of an import, `shadowed` whether one of its
locals takes such a name. `parses` counts calls into Tree-sitter's parser.

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/async-blocking-callgrind.sh /path/to/corpus --out-dir /tmp/ab
```

## Baseline (trunk 3f5afb4)

| graph | records | Ir | `lane` | `declared` | share | `shadowed` | share | parses |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| ripgrep | 51,590 | 5,113,667,373 | 4,064,274,947 | 1,593,587,030 | 31.2% | 286,765,659 | 5.6% | 5,015 |
| bevy_ecs | 189,288 | 12,298,374,644 | 8,702,489,979 | 3,270,395,321 | 26.6% | 586,168,539 | 4.8% | 11,244 |
| tokio | 281,765 | 20,431,712,985 | 14,883,547,757 | 6,821,422,122 | 33.4% | 1,012,844,107 | 5.0% | 20,282 |

The lane parses each body once to walk it. Then, for each path in the body that
goes through an import, `declares_type` parses the body again to look for one
name, and `may_be_shadowed` does so for each bare imported name. On tokio these
are 6,285 and 979 parses of bodies whose tree the lane still holds.

Answers: 20 (`async-blocking` with three flag sets, `effects` and `hash-order`,
over the four graphs), 12,414,849 bytes, sha256
`d7722f65a146a823c9046bd372c2788a9d47f27f0d159e6d1130f61e183a8311`.

## After: names read from the tree at hand

`CallReader` keeps the root of the tree that the lane walks anyway.
`declared_types` collects every type name that a body declares in one walk,
when the first path asks, and `may_be_rebound` walks the same tree. Neither
parses.

| graph | Ir | Δ Ir | `lane` | Δ | `declared` | `shadowed` | parses |
|---|---:|---:|---:|---:|---:|---:|---:|
| ripgrep | 3,404,826,395 | −33.4% | 2,355,961,974 | −42.0% | 127,982,352 | 55,749,660 | 3,441 |
| bevy_ecs | 8,794,822,779 | −28.5% | 5,200,641,309 | −40.2% | 289,255,280 | 95,098,448 | 8,433 |
| tokio | 13,270,003,766 | −35.1% | 7,724,650,051 | −48.1% | 507,007,723 | 201,965,745 | 13,062 |

Answers sha256: `d7722f65a146a823c9046bd372c2788a9d47f27f0d159e6d1130f61e183a8311`
(identical to the baseline, over the same graphs).

`effects` and `hash-order` still parse per question. They ask only about calls
that are effects, or functions that iterate a hash map: 7.1% of `effects` on
ripgrep, and no call at all in `hash-order` there.
