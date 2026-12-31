# ADR 0009: Per-Commit History Deltas

## Status

Accepted, 2026-12-10. Follow-up to upstream issue #519 (streamed replay and
chunked ingest).

> **Update:** a store no longer holds the deltas ([The Database Is the Engine](the-database-is-the-engine.md)). The JSONL file of
> `eg scan-history` still does.

## Context

`eg scan-history` replays every commit and used to write the whole tree at each
one. Readers relied on that: a record is present at commit `C` exactly when a
copy stamped `C` exists, so `--at`, HEAD-anchored lanes, `lifeline`, and the
store's per-commit node lookup all read one commit's copies directly.

The cost grows with commits × tree size. One commit of Egregore itself is about
527k records, so its 148 commits come to roughly 90 GB of JSONL, and an
embedded ingest still peaked at 8.8 GB for two commits after #519, because the
store holds every per-commit copy.

## Decision

History is persisted as per-commit deltas, and every reader rebuilds full
per-commit state from them.

- **Encoding** (`src/history_delta.rs`, `DeltaEncoder`). After redaction, each
  commit's records are grouped by stable ID and fingerprinted without their
  `temporal` and `producer` fields. A group equal to the previous replayed
  commit's group of the same ID is left out. The commit's `Commit` node gets a
  `history_delta` marker: `base_commit` (the previous replayed commit, absent
  on the first) and `retired` (IDs present at the base and gone now). The base
  is the previous commit in replay order, not the Git parent, so the encoder
  holds one tree's fingerprints and the rule is exact for merges too.
- **Reading** (`materialize`). Delta-marked `Commit` nodes form chains through
  `base_commit`, per repository (from the `Repository CONTAINS Commit` edges).
  A depth-first walk applies each commit's retirements and records, and every
  record in the state is emitted once per commit, stamped with that commit's
  temporal metadata. The `--graph` loader and the store's `read_all_records`
  run it, so every lane sees what a full-copy replay wrote. It is idempotent,
  so legacy full-copy graphs read unchanged. Only replay-owned code facts (the
  node kinds and edge labels `scan-history` writes, an exhaustive classifier)
  are carried: a record another producer stamped with a chain commit, such as
  a captured `BenchmarkRun` or a commit-pinned agent-memory evidence edge,
  describes that commit only and is never copied to later ones.
- **Ingest**. The store keeps a `DeltaChainIndex` of the stored markers. An
  edge stamped `C` whose endpoint has no version at `C` resolves to the
  endpoint's version live at `C`: the deepest version on `C`'s chain at or
  before it, unless a retirement of the endpoint lies in between. Markers are
  kept per `Commit` node, so repositories that share SHAs with different replay
  windows keep their own; markers with the same SHA and base share a chain
  node (their retirement lists cannot collide, since record IDs are minted per
  repository), and a node's parent is the base-SHA node with the longest
  ancestry. When two chains through `C` disagree on the live version, the
  endpoint is left unresolved rather than guessed.
- **Resume**. A resumed replay encodes its first new commit against the state
  at the frontier tip, computed from the frontier's deltas. A legacy full-copy
  frontier starts a new chain.
- **Version gate**. `SCHEMA_VERSION` 11 → 12, so an older reader refuses delta
  graphs rather than reading them as sparse snapshots.

## Consequences

- JSONL and store size track what changes, not commits × tree size. Ingest
  writes, interns, and embeds only the deltas.
- Readers still hold the rebuilt per-commit view in memory, so a `--data-dir`
  or `--graph` read of a long history is as large as before. Moving the lanes
  to read intervals (version valid from `C` until its next change) instead of
  copies is the follow-up that removes that cost; the reader contract does not
  change until then.
- `eg export` writes the stored deltas, not the rebuilt view.
- Two repositories in one store that share a commit SHA (a fork and its
  upstream) route a record at a shared commit by the repository its edges reach;
  a record no edge reaches from exactly one repository is applied to both
  chains. The same ownership check runs when another repository has an
  unmarked (legacy full-copy) `Commit` node at a chain SHA: that repository's
  records are left as stored, never folded into the other chain.
- A carried copy has no physical store node, so read-only vector lookups
  (`eg query similar`) resolve it to the stored version live at its commit.
- A history rewritten and replayed into the same store branches from the shared
  prefix; each branch rebuilds on its own.
