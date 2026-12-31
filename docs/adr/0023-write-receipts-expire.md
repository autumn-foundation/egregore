# ADR 0023: A Committed Write Receipt Lasts 24 Hours

## Status

Accepted, 2026-12-24.

> **Update:** the daemon and its receipts are gone, replaced by [The Database Is the Engine](the-database-is-the-engine.md).

## Context

The daemon keeps a receipt for each write, so that a retry with the same
idempotency key returns the first result. Since issue #639 a receipt costs only
its own size to write, but no receipt was ever removed. Each one stayed in
memory, with the ID of every record in its write, and in `idempotency.json`.
Memory at rest is what the servers must keep low (ADR 0022).

## Decision

1. **A committed receipt is dropped 24 hours after its commit.** The API
   contract already promised clients at least 24 hours, and clients retry within
   minutes. A longer time costs memory for retries that do not happen.
2. **A pending receipt is never dropped.** It holds the only copy of a write
   that has not reached the store.
3. **The daemon sweeps at startup, before the first request, and then hourly.**
   So a receipt lasts between 24 and 25 hours. A sweep that finds nothing to
   drop or to date writes no file.
4. **Receipts leave the files before they leave memory.** In the other order, a
   key could be used again while a file still held its old receipt, and a crash
   would restore the old receipt over the new pending one.
5. **A receipt with no commit time is dated at the first sweep.** An upgrade
   therefore frees the old receipts a day later, not at once.

6. **A finished background job expires with its receipt.** The daemon looks up
   a job by the same key, so a job that stayed would keep that key taken.
7. **An agent session leaves the daemon's table after 24 silent hours.** The
   table only feeds the `agents` count of `GET /v1/status`. The stored session
   records stay.

## Consequences

- A retry later than that is a new write. If the store still holds the same
  records it changes nothing. If a record has changed since, the retry puts the
  submitted version back as the newest one.
- The same key with a different payload is a conflict only within retention.
- Memory and disk for receipts follow the writes of the last day, not the age of
  the store.
- The retention is a constant. A flag can come when someone needs another value.
