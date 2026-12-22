# ADR 0017: Non-Codegraph ID Prefixes Stay Coupled to Their Schema Version, for Now

## Status

**Deferred**, 2026-12-21, by the Keystone architecture run. Review date
2027-06-21, or earlier at the trigger below. Extends nothing yet: ADR 0014's
identity epoch still covers the `codegraph` domain only.

## Question

ADR 0014 decoupled the `codegraph:v<N>:` prefix from `SCHEMA_VERSION`. The other
seven record domains still format their schema version into every ID:
`log:v{LOG_SCHEMA_VERSION}:`, `agent_memory:v{AGENT_MEMORY_SCHEMA_VERSION}:`,
and likewise `verification`, `artifact`, `project`, `semantic`,
`user_context` (`src/ir.rs`, the `*_stable_id` functions). Should they get an
identity epoch too?

## Evidence

**Tier 2, bump record** (`git log -G 'pub const <X>_SCHEMA_VERSION: u32 = '`
on `src/ir.rs`, trunk `b8b8fd9`):

| Domain | Created | Bumps | Last bump | Additive bumps that re-keyed |
|---|---|---|---|---|
| `log` | 2026-07-10 | 2 (#361 identity, #362/#364 additive) | 2026-07-17 | 1 of 2 |
| six others | 2026-05-18 .. 05-25 | 0 | never | 0 |

No domain other than `codegraph` has bumped in the last 157 days. No open PR
bumps one. #604 (out-of-repo log paths) asks for a design call that may.

**Tier 3, spike** (edge `eg`, a 2-commit repo and a 3-line log; script
`keystone/2026-12-21-log-prefix-flip-spike.sh` in the project files). It replays
the one additive log bump: the same scan under the `log:v2:` and the `log:v3:`
prefix, then `eg query log-deltas`.

| Store | Rows for the one logical signature |
|---|---|
| one scan | 1 |
| re-scan into the same `--data-dir` after a prefix flip | **2** (one hash tail under `log:v2:` and `log:v3:`) |
| same, over a concatenated `--graph` | **2** |

So the remedy the docs gave for a log bump, "re-scan", only holds into a
**fresh** `--data-dir`. Into the same store it reports every signature twice,
and `eg forget` retracts one record per call. The docs now say so
(`docs/schema/log-graph.md`, `docs/schema/schema-versioning.md`).

## Do nothing / decide later

Over the next 12 months, at the measured rate, no non-codegraph domain bumps
and nothing re-keys. If one does bump without changing its identity preimage,
that bump re-keys every record of the domain once: log records are re-scanned
into a fresh store (the source log must still exist); agent-memory and
project records have no re-scan and would be re-imported or stranded. That
cost is paid only at a bump, and the tripwire below makes the bump PR see it
before it merges.

## Decision

Defer. Freezing a domain's epoch is a **two-way door**: one constant and one
`*_id_epoch_for` map per domain, as ADR 0014 built for `codegraph`; it changes
no existing ID while the epoch equals the current version. Reversal is under
1 engineer-day. A two-way door is decided by the PR that needs it, not here.

**Default path:** the first PR that bumps a non-codegraph `*_SCHEMA_VERSION`
**without** changing that domain's identity preimage freezes that domain's
epoch at its current version in the same PR, following ADR 0014 and
`schema-versioning.md` §11. A bump that does change the preimage (as #361 did)
re-keys anyway and needs no epoch.

**Trigger to revisit:** any change to a non-codegraph `*_SCHEMA_VERSION`, or
2027-06-21, whichever comes first.

**Seam to keep open:** each domain mints through its own `*_stable_id`
function, and no caller formats a domain prefix itself.

**Fitness function:** `domain_id_prefix_tests` in `src/ir.rs` pins each
domain's prefix and version, so a bump fails CI with a message that points
here.

## Alternatives

- **Freeze all seven epochs now.** Same code as the default path, but it
  decides a two-way door with no bump in sight, and the floor (a measured
  cost, or a dated fact) is not met: the cost is zero until a bump happens.
- **Withdraw the prefix version entirely** (`log:<hex>`). Re-keys every
  existing record once to save a re-key that has not happened. Rejected.
