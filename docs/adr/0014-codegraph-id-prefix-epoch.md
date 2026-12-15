# ADR 0014: Codegraph Record IDs Carry an Identity Epoch, Not the Schema Version

## Status

**Accepted**, 2026-12-15, by Mark (decision card, "Accept, implement now").
Proposed 2026-12-14 by the Keystone architecture run. It changes what the
documented `codegraph:v<N>:` ID prefix means (ADR-0004 identity,
`docs/schema/schema-versioning.md` §11, the exported JSON Schema `id` pattern).
First drafted as 0011; renumbered 0014 because 0011 (ephemeral sidecar store),
0012 (auto-refresh) and 0013 (unit-cached history replay) landed on trunk first.

Update, same day: #581 merged while this record was in review and bumped
`SCHEMA_VERSION` 11 → 12, re-keying every codegraph ID again. The golden ID
test shipped here caught it in this PR's CI, as designed. The proposal now
freezes the epoch at **12**.

Path step 1 is implemented: `CODEGRAPH_ID_EPOCH = 12` mints every
`stable_id`, `codegraph_id_epoch_for` maps a shape version to the epoch its
IDs carry (used by the exported `id` pattern), and the corpus test pins the
epoch. Output is byte-identical to trunk before the change, because the epoch
equals the current `SCHEMA_VERSION`. Fitness functions:
`record_id_format_tests` (golden ID, cascade, epoch minting, version → epoch
map) in `src/ir.rs` and `id_pattern_tests` in `src/schema_export.rs`.

## Problem

`stable_id` formats the codegraph `SCHEMA_VERSION` into every ID:
`codegraph:v{SCHEMA_VERSION}:{blake3(preimage)}`. The preimage is the ADR-0004
identity tuple; the version is not part of it. So a bump that changes no
identity input still gives every code record a new ID, and that ID change
cascades into the hash of every record whose preimage holds another record's
ID (edges, symbols under a repository).

The cost is paid by every store at every bump, and it is not recoverable:

- **A re-ingest adds a second live generation instead of superseding** (supersession keys on ID). The documented remedy is a fresh `--data-dir` and a full re-scan (`docs/cli/store-upgrade.md`).
- **Agent memory that cites code is stranded.** Decisions, observations and verification evidence link to `codegraph:v<N>:` IDs. After a bump those targets do not exist in the rebuilt store.
- **There is no mapping back.** Only root records keep their hash suffix across a bump, so the suffix-matching workarounds in `src/query/repo.rs` and `src/query/unreferenced.rs` ("so a version bump never splits a repo") help for the `Repository` record alone.

## Evidence

**Tier 2: bump record (git history of `src/ir.rs`, trunk `deb46ea`).**

| Bump | Merged | Issue | Identity input changed? |
|---|---|---|---|
| 1 → 3 | 2026-05-19 | #7 | yes, Repository id source |
| 3 → 4 | 2026-05-21 | #33 | yes, stable symbols |
| 4 → 5 | 2026-06-30 | #100 | yes, normalized paths |
| 5 → 6 | 2026-07-15 | #135 | no (additive) |
| 6 → 7 | 2026-07-20 | #443 | no (additive) |
| 7 → 8 | 2026-07-21 | #445 | no (additive) |
| 8 → 9 | 2026-08-14 | #117 | no (additive, "never an identity input") |
| 9 → 10 | 2026-09-16 | #256 | no (additive) |
| 10 → 11 | 2026-09-22 | #224 | no (new `NodeKind`, field additive) |
| 11 → 12 | 2026-12-14 | #581 per-commit deltas | no |

Seven of the ten bumps (70%), and all seven since July, changed no identity
input, per `docs/schema/schema-versioning.md`. Each re-keyed every codegraph
record. The rate since 2026-07-15 is seven bumps in 152 days.

The coupling already costs code. #100's PR needed three follow-up fixes for
multi-version IDs ("make repository identity validation version-aware",
"translate exact repo-ID selectors to highest version"). The resulting
compensation code lives in `src/identity.rs`, `src/query/repo.rs` and
`src/query/unreferenced.rs`.

**Tier 3: spike (2026-12-14, ~2 h).** Three debug builds of trunk `deb46ea`
scanned one fixture repo (97 `.rs` files: `xtask/`, `src/languages/`,
`src/query/`, `src/identity.rs`, giving 32,605 records):

| Build | IDs re-keyed vs trunk | Hash suffix kept | Evidence links broken (`eg audit evidence-links`) |
|---|---|---|---|
| A: trunk (v11) | (baseline) | (baseline) | 0 / 1 |
| B: `SCHEMA_VERSION` 12, nothing else | **32,605 / 32,605 (100%)** | **1 / 32,605** (`Repository`) | **1 / 1 (100%)** |
| C: `SCHEMA_VERSION` 12, IDs minted from a frozen epoch 11 | **0 / 32,605** | 32,605 / 32,605 | 0 / 1 |

With the version and timestamp fields normalized, A and C are byte-identical.
The evidence link was one `eg write decision --evidence-target <symbol id>`
record, appended to each graph.

Implementation cost from C's full test run (`--all-targets`, default config,
HF tests skipped): 12 failures. Eight are pinned characterizations of the
`schema_version` field, and any bump pays those. Four are the decision's own
cost: three in `schema_export` (the exported JSON Schema pins the `id` pattern
to `codegraph:v{SCHEMA_VERSION}:`) and `token_cost_corpus_ids_match_current_schema_version`,
which encodes this coupling.

## Do nothing / decide later

`SCHEMA_VERSION` keeps bumping at the measured rate: about 9 to 14 more over
the next 12 months: the August to December pace
is about 9 a year, the July to December pace about 14. At each bump, every
store, including the shared memory store, must be rebuilt from source in a
fresh `--data-dir`. Every agent-memory and verification evidence link into code
breaks, and `eg audit evidence-links` reports it broken. Nothing can map the
old links forward, because 1 in 32,605 IDs keeps its suffix. Agent memory
written before the last bump becomes citations that resolve to nothing, so
the store forgets why choices were made at the rate the extractor gains
features. The compensation code stays and grows with each new consumer of
`parse_codegraph_id`.

Nothing breaks loudly. The cost is silent loss of cross-domain links, and it
compounds with agent-memory volume.

## Decision

Add `CODEGRAPH_ID_EPOCH` in `src/ir.rs`, set to the current
`SCHEMA_VERSION` (12), and mint `stable_id` from it. `SCHEMA_VERSION` keeps its
job as the record-shape version in the `schema_version` field and the reader
gate. The epoch is bumped only when an ADR-0004 identity preimage changes, as
#7, #33 and #100 did. A bump like #581's then leaves every ID in place.

**Reversibility: two-way door in code, contract change in meaning.** Re-coupling
takes about half an engineer-day and costs one re-key, which is what every bump
costs today. It goes through an ADR only because it changes the documented ID
contract and the exported JSON Schema. The status quo is the one-way door
here: each bump strands links irreversibly.

## Alternatives

- **Do nothing.** The baseline above.
- **Drop the version from the prefix (`codegraph:<hash>`).** Re-keys every store once, now. It is strictly worse than freezing the current value, which re-keys nothing.
- **Ship an old → new ID migration at each bump.** Not possible without re-extraction, because suffixes cascade (1 / 32,605 survive). Rewriting the targets of agent-authored claims would also edit agent memory.
- **Defer.** Freezing later is just as cheap in code, but every bump before the decision re-keys every store once more. #581 has already paid one such re-key.

## Path

1. **Abort point.** Add `CODEGRAPH_ID_EPOCH = 12`, use it in `stable_id` and in the exported `id` pattern, and re-point the corpus coupling test at it. Output stays byte-identical today, because the epoch equals `SCHEMA_VERSION`. If nothing else happens, nothing has changed.
2. The next bump moves `SCHEMA_VERSION` to 13 and leaves the epoch at 12. This is the first divergence, and nothing is re-keyed.
3. `schema-versioning.md` gains the epoch rule. `store-upgrade.md` says an additive bump no longer needs a fresh `--data-dir`.
4. Keep the suffix-matching compensations: stores written before step 1 still mix v1 to v12 prefixes.

Failure scenarios walked:

- **A reader infers record shape from the ID prefix.** Callers of `parse_codegraph_id` use it to recompute repository IDs or to pick the newest generation. Spike C passes those tests. The reader gate keys on the `schema_version` field, not the prefix.
- **A preimage change ships without an epoch bump,** so two different facts would collide on one ID. The pinned-golden fitness test fails on any change to the ID of a fixed preimage, and the epoch rule is part of review.
- **An old binary meets a v13 record with a v12 prefix.** It rejects the record on the `schema_version` field with `unknown_schema_version`, the same as today.

## Success metric

- IDs re-keyed by a bump that changes no identity input: **100% now, target 0%**.
- Codegraph evidence links broken by such a bump: **100% now, target 0%**.
- Review date: **2027-06-14**. By then, count the bumps merged since acceptance and the re-keys they caused (target: 0 for additive bumps).
- Fitness functions, shipped now: `codegraph_record_id_format_is_pinned` (a golden ID) and `a_prefix_change_rekeys_the_suffix_of_every_dependent_id` (pins the cascade the suffix workarounds cannot see). Added on acceptance: `stable_id_is_minted_from_the_identity_epoch`, `epoch_for_a_schema_version_is_coupled_before_the_freeze_and_frozen_after`, and `schema_export::id_pattern_tests`. The golden ID is what fails if `stable_id` is ever re-coupled to `SCHEMA_VERSION`, at the next shape bump.

## Reproduce

The spike script is in the project's shared files at `keystone/2026-12-14-rekey-spike.sh`. Outline:

```bash
git worktree add /tmp/spike deb46ea && cd /tmp/spike
cargo build --bin eg && cp target/debug/eg /tmp/egA            # trunk
sed -i 's/SCHEMA_VERSION: u32 = 11/SCHEMA_VERSION: u32 = 12/' src/ir.rs
cargo build --bin eg && cp target/debug/eg /tmp/egB            # plain bump
# add `pub const CODEGRAPH_ID_EPOCH: u32 = 11;` and use it in stable_id's format!
cargo build --bin eg && cp target/debug/eg /tmp/egC            # frozen epoch
for v in A B C; do /tmp/eg$v scan <fixture> --out g$v.jsonl; done
/tmp/egA write decision ... --evidence-target <a Symbol id from gA> --out dec.jsonl
for v in A B C; do cat g$v.jsonl dec.jsonl > m$v.jsonl
  /tmp/eg$v audit evidence-links --graph m$v.jsonl --format json; done
```
