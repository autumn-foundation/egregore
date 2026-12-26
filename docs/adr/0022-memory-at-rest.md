# ADR 0022: The Servers Give Memory Back

## Status

Accepted, 2026-12-24.

## Context

The daemon and `eg serve` run for days on hosts that bill for the memory in
use. Calls come in bursts, with long pauses between them. So the memory at rest
costs more than the peak, and the peak decides whether the host kills the
process.

A heap profile of a store with 840,000 records showed three causes on our side:

- **Lookup tables.** The adapter kept about eight maps from record ID to stored
  versions, most with their own copy of the ID text: 0.5 GB.
- **Freed memory that stayed.** glibc keeps freed pages in its arenas. After
  startup and after each query, 0.8 GB or more was free but still resident.
- **Copies kept for the next call.** The kept reads of the store (`eg serve`
  records, daemon snapshots) stayed until the next write, however late.

A `blast_radius` call also copied every record of the store to leave out the
records that are not at HEAD, once for each call that ran.

## Decision

1. **The binaries use jemalloc** on x86-64 Linux with glibc, with its background
   thread on. The thread returns freed pages while the process is idle. We
   measured glibc with one arena and mimalloc on the same store. Neither
   returned the memory. Other targets keep the system allocator. The library
   does not choose an allocator.
2. **One lookup table per record type.** It maps a record ID to its versions.
   The ID text is the text the store already holds in its string interner. A
   record with one version, the usual case, needs no list.
3. **A kept copy lives two minutes past its last use** (`KEEP_IDLE`). Then it is
   dropped, and the next call reads the store again. Two minutes is longer than
   the pauses inside a burst.
4. **The HEAD view is a slice.** `eg serve` puts the records that are not at HEAD
   at the front of its kept copy. The view is then the rest, which concurrent
   calls share. A tombstone stays behind the records it deletes. If a record off
   HEAD was written again after its tombstone, the order stays and the view is a
   copy, as before.

## Consequences

- The first call after a pause of two minutes reads the store again. On the
  measured store that took about 10 to 25 seconds, as after a write.
- jemalloc is a C dependency of the binaries on one target. A test checks that
  both binaries run on it with the background thread.
- jemalloc reserves more at startup than glibc. On AletheiaDB 0.5.0 the startup
  peak rose from 5.9 to 6.2 GB on the measured store. The AletheiaDB change that
  removes the double property maps brings it to 2.6 GB.
- What is left at rest is mostly the graph itself, inside AletheiaDB.
- Read tools still take a full copy of the store. Answering them inside the
  daemon, from AletheiaDB, is the next step. ADR 0024 does it for
  most of them.
