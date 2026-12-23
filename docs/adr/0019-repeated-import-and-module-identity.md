# ADR 0019: Repeated Imports and Modules Get a Source-Order Ordinal

## Status

**Accepted**, 2026-12-23, by Mark (issue #623). Extends ADR 0004 to `Import` and `Module`
nodes and clarifies when ADR 0014's identity epoch is bumped.

## Problem

The ID of an `Import` node hashed `(repository, path, import text)`, and that of
a `Module` node `(repository, path, qualified name)`. Neither is unique in a
file:

- The same `use` can appear in two functions.
- One module can be declared twice, under `#[cfg(x)]` and `#[cfg(not(x))]`.

Each case gave two different records under one ID, plus identical `IMPORTS` or
`CONTAINS` edges. A store keeps the last record of an ID, so the first import
site and the first `cfg` gate were lost. A scan of this repository repeated 224
`Import` records. The Python, Go and TypeScript extractors had the same rule for
imports.

## Decision

The first occurrence in a file, in source order, keeps the plain ID. Each repeat
appends its ordinal (`1`, `2`, …) to the preimage and carries it in the existing
`disambiguator` field. The edges then differ too, because their targets do. This
is `repeatable_node_id` in `src/languages/common.rs`, used by all four
extractors.

`CODEGRAPH_ID_EPOCH` and `SCHEMA_VERSION` do not change. The epoch exists so
that evidence links survive (ADR 0014). Every node ID that was unique keeps its
value, so a bump would break every link to protect none. The only other IDs that
move are those of edges into or out of a repeat, such as the `DEFINES` edge of a
function in the second `cfg` module, which used to start at the shared ID. No field or kind is
new, so readers need no gate. `CACHE_SCHEMA_VERSION` is bumped, so that a
refresh extracts unchanged files again.

## Consequences

- A link to a formerly shared ID still resolves. It now names the first site,
  where a store used to hold the last one.
- An existing store gains the lost records at the next scan and ingest, or at
  the next refresh.
- As with symbols, the ordinal follows source order. A new copy inserted above
  the others shifts the later ordinals.
- SCIP export gives the two modules of a `cfg` pair distinct monikers, because
  it already reads `disambiguator`.

## Alternatives

- **Drop only identical records.** Removes the duplicate edges and still loses
  the first import site and the first `cfg` gate.
- **Merge the records of one ID.** Needs a list of spans on the record, which
  every reader of `span` would have to learn.
- **Put the ordinal in every ID, as symbols do.** Moves every `Import` and
  `Module` ID and needs an epoch bump.
