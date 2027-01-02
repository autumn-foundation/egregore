# `query lock-order` baselines (Bolt)

Deterministic counters for `eg query lock-order --graph`, recorded with
`scripts/perf/lock-order-callgrind.sh`. Wall-clock is not a counter here: the
containers these runs use have shared vCPUs.

## Workload

`eg scan` graphs of ripgrep `3e85c6c`, bevy_ecs of bevy `bdeecf1` and tokio
`96a844a`, with the default flags of the lane. The answers also cover this
repository at `dae883f`.

`lane` is the inclusive cost of `query::lock_order::lock_order`; most of the
rest is the read of the graph. `callees` asks which functions a call may be of.
`rewrite` writes macros such as `assert!(..)` as calls, so that the syntax tree
holds what they run. `parses` counts calls into Tree-sitter's parser.

```bash
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release --bin eg
scripts/perf/lock-order-callgrind.sh /path/to/corpus --out-dir /tmp/lo
```

## Baseline (trunk dae883f)

| graph | records | Ir | `lane` | `callees` | share | `rewrite` | share | parses |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| ripgrep | 51,626 | 2,224,912,948 | 1,171,512,209 | 290,610,260 | 13.1% | 212,833,843 | 9.6% | 703 |
| bevy_ecs | 188,988 | 18,257,045,376 | 14,663,830,644 | 6,127,037,913 | 33.6% | 3,623,337,746 | 19.8% | 6,293 |
| tokio | 281,627 | 26,008,398,624 | 20,453,933,651 | 7,347,885,851 | 28.3% | 5,484,056,343 | 21.1% | 14,685 |

The lane asks 44,336 times on tokio which functions a call may be of. Each time
it goes through every edge of the calling function, looks up the function at the
other end by its record ID, and then compares the name. A function there has one
edge for each candidate of each ambiguous call.

The rewrite parses a text to find its macros, parses the text with the calls to
see whether that is still Rust, and then parses the same text again for the next
round. The lane parses it once more to walk it. A body with one `assert!(..)` is
parsed four times, for two texts. `swapped-args` and `who-matches` share the
rewrite.

Answers: 28 (`lock-order` with three flag sets, `swapped-args` with three,
`who-matches` with one, over the four graphs), 5,678,909 bytes, sha256
`5fe3f1c995353f8224f55cd87148d9d824ddbd9f61290d59b64e9524d6c95fc6`.

## After: candidates by name, and one parse per text

`World::called` looks up the functions that a caller has edges to once, when its
body is read, and keeps them by their last name. `with_macros_as_calls` returns
the tree of the text that it returns, and starts each round from the tree of the
round before.

| graph | Ir | Δ Ir | `lane` | Δ | `callees` | Δ | parses |
|---|---:|---:|---:|---:|---:|---:|---:|
| ripgrep | 1,866,596,311 | −16.1% | 812,419,722 | −30.7% | 39,193,931 | −86.5% | 612 |
| bevy_ecs | 10,986,846,999 | −39.8% | 7,390,193,889 | −49.6% | 575,113,420 | −90.6% | 4,491 |
| tokio | 16,634,910,586 | −36.0% | 11,073,557,755 | −45.9% | 516,548,220 | −93.0% | 11,023 |

The harness reports `rewrite=0` here: the compiler inlines the rewrite, so it
has no symbol of its own. The calls into the parser show its effect.

Answers sha256: `5fe3f1c995353f8224f55cd87148d9d824ddbd9f61290d59b64e9524d6c95fc6`
(identical to the baseline, over the same graphs).

`swapped-args` shares the rewrite. With default flags, under callgrind:

| graph | before | after | Δ Ir |
|---|---:|---:|---:|
| ripgrep | 2,266,696,387 | 2,070,973,813 | −8.6% |
| bevy_ecs | 9,734,668,912 | 8,351,670,332 | −14.2% |
