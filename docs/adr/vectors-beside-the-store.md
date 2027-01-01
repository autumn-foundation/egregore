# ADR: Vectors Beside the Store

## Status

Replaced on 2027-01-01 by [Vectors in the Store](vectors-in-the-store.md). Accepted,
2026-12-26. Mark asked for "embeddings on the egregore index" and for
a fix of its search by meaning.

## Context

A store that `eg serve` feeds had no vectors, so `search_code` always answered
`missing_semantic_index`. The daemon ingest writes no vectors, and
`eg ingest --embed` needs the store for itself.

The path that exists does not fit a served store either:

- `semantic_search` reads every record for each question, several gigabytes on
  a large store.
- The default model takes 236 s of four cores for 19,241 symbols. The model
  runs in the client, for each question.
- A vector that AletheiaDB holds costs about 4.4 KB of memory (measured with
  256 dimensions), which is about 500 MB for 120,000 symbols. Memory is what a
  Sprite is billed for.

## Decision

`eg daemon run --embed` keeps one vector for each symbol in the memory of the
daemon, beside the store.

- **The model** is `minishlab/blink-code-16M-int8`: a table of token vectors
  with a mean, 256 dimensions, MIT license, 18 MB to download once. It runs on
  one core. No text leaves the host, and no key is needed.
- **The index** is one byte per dimension and a scan of all vectors. It has no
  graph of neighbors, so it misses nothing.
- **No file.** The vectors are worked out again at each start. Nothing on disk
  can be stale, damaged or from another model, and a new model needs no
  migration.
- **One thread** first passes over the whole store and then follows the writes.
  It holds the store only to copy the text of 512 records, never while the model
  loads or runs. What an agent just wrote goes before the first pass.
- **The store decides what is live.** A question ranks the vectors, then reads
  the best ones from the store at `HEAD`. A deleted symbol is never a row.
- **Symbols only**, and not all of them: no tests, constants, statics,
  variables, imports or `impl` blocks. The text is the path, the name and the
  body.
- **Off by default**, since the first start downloads the model.

The verb is `code_search`. It takes the text of the question, so the daemon
embeds it with the same model. The tool `search_code` uses it when the store has
no vector index of its own. A store from `eg ingest --embed` keeps its path.

## Measurements

Four cores, zerg and littleguy, 19,241 symbols without tests. The questions are
1,500 doc comments; the right answer is the symbol that the comment is from.

| Model | First is right | In the first 5 | In the first 10 | Time |
| --- | --- | --- | --- | --- |
| `all-MiniLM-L6-v2` (the default of `--embed`) | 14.3% | 32.2% | 40.9% | 236 s |
| `blink-code-16M-int8` | 17.4% | 38.0% | 46.4% | < 1 s |
| the same, without constants, variables and `impl` | 18.5% | 40.0% | 49.0% | < 1 s |

A doc comment is a hard question, since many symbols can fit it. Use the table
to compare models, not as the rate of right answers.

One byte per dimension loses nothing against `f32` there. In Rust, one text
takes 0.22 ms on one core.

A daemon over 538,906 records, with a page of `browse_nodes` and a write over
and over from its first second:

| | without `--embed` | with `--embed` |
| --- | --- | --- |
| Every stored symbol has a vector after | | 3.4 s |
| `browse_nodes`, median / slowest | 245 / 263 ms | 255 / 272 ms |
| A write, median / slowest | 33 / 45 ms | 33 / 48 ms |
| Memory after | 2,284 MB | 2,361 MB |
| `code_search`, median | | 80 ms |

The memory of that daemon moves by more than the difference between two runs.
By count, a vector takes about 300 bytes with its ID. The loaded model takes
about 80 MB, and leaves the memory two minutes after its last use.

### The confidence bars

The bars of the default model do not fit another model. Over four repositories,
20 of the 27 labeled questions of `corpus/semantic_relevance_corpus.json` reach
0.50, and so do 7 of the 20 questions with no answer in the code. Over this
repository alone, the lowest labeled question scores 0.37. So `confident` starts
at 0.50 and `weak` at 0.37. The verdict separates less well than the one of the
default model, so read the rows.

## Alternatives

- **A paid embedding API.** About $0.50 for one pass over 24 million tokens at
  $0.02 per million (estimate). It sends all code to a third party, needs a key
  on the index host, and a question waits for the network.
- **Vectors in AletheiaDB.** Ten times the memory or more, and every start reads
  them again.
- **A file beside the store.** It saves some seconds of one core at a start, and
  adds a file to keep in step with the store.

## Limits

- After a start, an answer can miss code for some seconds. `coverage.state` is
  then `building`.
- A question reads at most 4,096 of the best matches from the store. In a store
  where most matches are deleted code, or code of another repository, an answer
  can have fewer rows than asked. `coverage.ranked` says how many were read.
- `as_of` is not supported, and neither is agent memory. Both need
  `eg ingest --embed`.
- A store that keeps its history as versions
  ([ADR 0025](0025-history-as-versions.md)) reads every record for a question,
  as the other tools do there.
