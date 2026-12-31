# ADR 0018: A Store's String IDs Stay Append-Only Across Restarts

## Status

Withdrawn, 2026-12-28. `AletheiaDB` 0.5.0 keeps the IDs itself: each index
directory has an append-only string table, and the index files store positions in
it (its issue #4021). `string_table::pin_string_ids` is gone.

`tests/integration/stored_record_repair.rs` still builds the disk of a process
killed between the renames, for a plain and an encrypted store, and passes
without the pin. We also killed 133 real ingests, 90 of them after the new string
table was in place and before the other index files were. Every record that had
reached the store stayed, with its own strings.

Before that: accepted, 2026-12-22, for `AletheiaDB` 0.4.0. Fixed the cause of
#613.

> **Update:** the repair command and the old layout are gone ([The Database Is the Engine](the-database-is-the-engine.md)).

## Context

`AletheiaDB` 0.4.0 stores strings (labels, property keys, property values) as
IDs. An index persist replaces these files, each by an atomic rename, in this
order: `strings/interner.idx` (ID to string), `graph/adjacency.idx` and
`temporal/versions.idx` (which hold the IDs), and `manifest.idx`.

An open gives the strings new IDs. It decodes the write-ahead log first, which
interns the property keys, and loads the saved table after that. The engine
translates the saved IDs as it loads (its issue #3490), so the open is correct,
but the next persist writes a table in the new order.

A process killed after the first rename and before the others leaves the new
table beside graph files with the old IDs. The IDs are in range, so every later
open resolves them to unrelated strings and reports nothing. The next persist
makes the result permanent. This needs a kill inside the first persist after a
restart, and a service that restarts in a loop gets many of them.

## Decision

Before every open, Egregore loads the saved table into the process-wide
interner (`string_table::pin_string_ids`). The interner is empty at that time,
so each string gets its saved ID, and the log's keys and all new strings come
after them.

The invariant: **for every saved ID `i`, the live string of `i` is the saved
string of `i`.** The interner never removes or renumbers a string, so each table
that the process writes has the table on disk as its prefix. The engine writes a
table before the files that use it. Therefore the table on disk resolves the IDs
of every graph and temporal file on disk, whichever rename was the last.

## Consequences

- An open decodes the string table twice.
- The rule covers the first store that a process opens. The interner is shared,
  so a process that opens a second, unrelated store gives its strings other IDs
  and that store keeps the old exposure. A daemon and each `eg` write command
  open one store.
- A store that was damaged before this change stays damaged.
  `eg repair run --records` finds the records that no longer decode
  (`docs/cli/repair.md`).
- When `AletheiaDB` ties its index files to one generation, or keeps the IDs
  itself, this step can go.

## Alternatives

- **Keep the previous index directory and restore it after a kill.** Needs a
  copy of every index per persist, and a hook into the engine's own background
  persist, which it does not have.
- **Wait for an engine fix.** 0.4.0 is the newest release, and the damage is
  silent and permanent.
