# ADR 0014: Unit-Cached History Replay

## Status

Proposed, 2026-12-14. Follow-up to [ADR 0009](0009-per-commit-history-deltas.md)
(per-commit deltas), which shrank the *output* of `eg scan-history` but not the
work: every commit still rebuilds, stamps, redacts and fingerprints the whole
tree.

> **Update:** replaced by [The Database Is the Engine](the-database-is-the-engine.md).

## Context

Measured on Egregore's own history (4 cores, ~600k records per commit), a
steady-state commit cost about 15 s, of which:

| Phase | Cost |
| --- | --- |
| Clone and stamp every memoized source record | ~3 s |
| Cross-file passes and cloning their ~450k records | ~4 s |
| Batch partition | ~1.7 s |
| Delta encode (serialize and hash every record) | ~5 s |

About a third of all of it was `memcpy`: a `GraphRecord` is 3,568 bytes inline
(every edge pays the `Node` variant's size). The delta encoder then drops 95%+
of those records as unchanged. A full-history `eg init` of the repository took
well over an hour.

## Decision

The replay keeps the final content of every **unit** from one commit to the
next and only rebuilds units whose inputs changed. The delta for a commit is
computed from the rebuilt units alone.

### Units

| Unit | Raw input | Context it reads |
| --- | --- | --- |
| `File(path)` — the path's extraction records | `(path, blob OID)` extraction from `ReplayMemo` | crate attribution and out-of-line test membership of every path its nodes carry; the same-file resolution of each of its unlabeled `CALLS` edges |
| `Calls(path)` — the path's cross-file `CALLS` edges and unresolved-call markers | the path's `FileCallMaps` from `IncrementalCallResolver` | crate attribution and test membership of its node paths |
| `Global` units — IMPLEMENTS, macro, CONSTRUCTS/route, IMPORTS-target records | recomputed every commit | as above |
| `Commit` — Commit/Change/ChangedIn/parent/skip-diagnostic records | always rebuilt (their IDs name the commit) | — |

A unit's **content** is its records after every per-commit pass (same-file
labeling, test scope and roles, crate attribution, redaction), serialized
without `temporal` and `producer`: exactly the lines ADR 0009's fingerprint
hashes. A unit is rebuilt when its raw input or its context digest differs from
the previous commit's; otherwise its stored content stands.

### Delta from units

The replay keeps, per record ID, the units that contribute records to it. For
a commit:

1. rebuild dirty units and replace their stored content;
2. the dirty IDs are the IDs of the old and new content of every rebuilt unit;
3. for each dirty ID, fingerprint the group of all its stored lines (from every
   contributing unit, rebuilt or not) with ADR 0009's group fingerprint; a
   changed fingerprint writes the whole group stamped with the commit, an ID
   with no lines left is retired;
4. the per-commit redaction diagnostic is built from per-unit redaction counts.

### Invariants

- **I1 (exactness).** For every commit, the written lines equal what the
  full-tree pipeline followed by `DeltaEncoder` writes. Output is a bytewise
  line sort, so line equality is byte equality.
- **I2 (unit purity).** A unit's content is a pure function of its raw input and
  its context values; the context digest covers every context value the passes
  read for that unit.
- **I3 (resolver exactness).** `IncrementalCallResolver` reuses a file's result
  only when the file's facts, the aux-helper remap and every index entry its
  resolution read are unchanged (property-tested and mutation-checked).
- **I4 (key disjointness).** Per-file call maps have disjoint keys (caller IDs
  carry their path, ADR 0004), so per-file emission equals merged emission. A
  collision is detected and the replay falls back to the full pipeline,
  handing its fingerprint state to `DeltaEncoder::resume`.
- **I5 (bounded memory).** Stored content is one tree's serialized lines, not
  `GraphRecord` values.

### Verification

The full pipeline stays as the reference and the fallback. Equivalence tests
replay fixture histories both ways and compare outputs byte for byte; the
egregore history windows used to measure this change are compared the same
way. Each part of the context digest (crate attribution, test-file
membership, same-file call labels) and the "sources changed" rebuild trigger
were mutation-checked: removing any one makes the equivalence tests fail.

### Measured

Egregore's own history, 4 cores, release build, `--no-index`:

| Range | Before (trunk + #605) | After |
| --- | --- | --- |
| 80 commits (`07a737f..edd33ae`) | 165 s | 69 s |
| A steady commit at HEAD | ~15 s | ~1 to 4 s |

Output for the 80-commit range is identical to the reference record for record
(the `Repository` and window nodes, which embed the checkout's `HEAD`, aside).
Blob extraction for a commit's changed files now runs on every core.

## Consequences

- Per-commit cost tracks what changed, not the tree size, except for the
  global units (small) and per-path context digests (lookups, no copies).
- Adding a per-commit pass that mutates records now means declaring what it
  reads in the unit context digest. The equivalence tests are the guard.
- The resumed-replay path (`--resume-from`) keeps the full pipeline.
