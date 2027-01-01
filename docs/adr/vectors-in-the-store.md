# ADR: Vectors in the Store

## Status

Accepted, 2027-01-01. Mark: "I just want to be able to swap embedding models, and we
should be embedding inside the altehia store. That is whole thing that should be driving
the drift queries, the temporal vector index".

It replaces [Vectors Beside the Store](vectors-beside-the-store.md). It also takes back a
part of [The Database Is the Engine](the-database-is-the-engine.md): `query drift` and
`query drift-reach` do not go with the old store (#870), and they now have what they need
(#675).

## Context

Each process made its own vectors, kept them in memory, and lost them at its end. So:

- There was one model, `minishlab/blink-code-16M-int8`. A better one that needs
  minutes for a repository cannot run at each start.
- Nobody kept the vector of an old version. `query drift` compares two versions, so it
  had nothing to compare, and answered from records that no `eg` command wrote.

AletheiaDB has an index for this: of each vector that a node ever had, by time.

## Decision

**A vector is a node.** A `Vector` node stands for one symbol, decision, failure or
observation. It has a version for each text that this node ever had, from the same
moment as the code. A change that only moves a symbol makes no version, because the text
is the path, the name and the source, and not the line. Tests, constants, imports and
`impl` blocks get no vector, as before.

**A model is a node too.** The `EmbeddingModel` node names the provider, the model, its
width and the hash of its weights. All the vectors of a model are one generation, and one
generation is live. An answer never compares two generations.

**To swap is to make a new generation.** [`eg embed`](../cli/embed.md) and
`eg serve --embed-model` ask the new model for one vector first. When that works, the
new generation takes the place of the old one, and every text gets a new vector, the
history included. When it does not, the old vectors stay as they are.

**The temporal vector index finds the drift.** AletheiaDB names the nodes with a change
of at least the threshold. Egregore reads the versions of these nodes only, compares
each one with the one before it, and names the two commits. It stores no drift record: a
`SemanticDrift` is made for an answer. So no record can be older than the vectors, and
another threshold needs no new pass.

**Who chooses the model.** A person, with a flag. A model that runs on this machine is
the default. A model behind an API gets the source of the code and the text of the
claims, so nothing chooses one by itself:

- `egregore.toml` cannot name a model. Somebody else can write that file, in a
  repository that you only scan.
- `OPENAI_API_KEY` goes to `api.openai.com` only. Another server gets
  `EGREGORE_EMBED_API_KEY`, over https or on this machine.
- `eg mcp` reads a copy of the store. It sends the question to the model of the store, and
  never code that has no vector yet.

## Limits of AletheiaDB 0.7.0

- An index has one width for its life, and cannot be removed. A database has at most ten.
  So the schema has eight properties for vectors, each for one width. A model with a width
  that the store had before uses that property again. A ninth width is an error with a way
  out: a new store.
- An index with one byte for each number cannot be read again after a save. It is then
  built anew at each open, 30 s for 14,633 vectors of 1,536 numbers. So the index has four
  bytes for each number.
- The index orders versions by the time of the write, and a correction is a write too. So
  it can name a node that did not change. The versions decide.

## Measurements

60 commits of this repository, 14,633 vectors, 4 cores. The vectors are random, which is
the slowest case for the index.

| | No vectors | 256 numbers | 1,536 numbers |
| --- | ---: | ---: | ---: |
| Memory at rest | 595 MB | about 615 MB | about 805 MB |
| Open | 2.5 to 3.8 s | 3.0 s | 4.1 s |
| Store on disk | 95 MB | 133 MB | 338 MB |
| To fill the index | | 13 s | 96 s |
| A search | | 2 ms | 4 ms |
| Which nodes drifted | | 30 ms | 90 ms |

With real texts and a stand-in for the API, `eg embed` took 9 s for 14,174 versions of
9,614 symbols. It sent 12,257 texts, because the same text goes to the model once. A
second run took 3.4 s and sent none. `eg query drift` took 3.2 s, nearly all of it to
open the copy.

`openai:text-embedding-3-small` takes the third column. `--embed-dimensions 512` makes
its vectors shorter, and then the index takes a third of that.

## Alternatives

- **Vectors in memory, and a file for each model.** It gives the swap and no history.
- **The vector as a property of the symbol.** A new model would then write a version of
  every symbol, and "when did this code change" would find it.
- **`SemanticDrift` records in the store.** They need a threshold at the time of the
  write, and go stale when the model changes.
- **The snapshots of the index for a search of the past.** A search with `--tx-as-of`
  still compares every vector. It is a rare question, and the answer is exact.

## Limits

- The confidence bars (0.50 and 0.37) are measured for the default model. For another
  one the verdict is `uncalibrated`, and the scores still rank.
- The threshold of a drift, 0.20, is measured with `all-MiniLM-L6-v2`
  ([drift-calibration.md](../cli/drift-calibration.md)). Models differ in how far a
  change moves a vector, so look at the first answers and set `--threshold`.
- A commit that a merge brought in has no code in the store, so a change in it counts as
  one of the merge.
- An edit that no commit has is no part of a drift.
