# `eg query evidence-freshness` — Evidence-Link Freshness Verdicts

**Issue:** #85 — _Flag agent observations whose cited code has drifted since recording_

---

## Overview

`eg query evidence-freshness` flags each **agent observation** by whether the code it
cites has **drifted** since the observation was recorded. For every
`Observation` / `Decision` that cites a code handle (file/symbol at a recorded
commit or valid-time), it returns a per-evidence-link **freshness verdict** so
you can downgrade trust in stale notes instead of acting on a span the live code
has already invalidated.

> **A `drifted` / `unresolved` verdict is a freshness lead, never a truth
> claim.** It states only that the *evidence basis moved* — not that the
> observation is now false, superseded, or correct. A `drifted` verdict is a
> reason to **re-verify**, not proof the note is wrong.

Strictly **read-only**, **local-first**, and **deterministic**: no network
access, no hosted indexing, no remote crawling, no mandatory remote embeddings.
The workflow creates, modifies, and deletes **zero** records — re-running it
against an unchanged store produces byte-identical output.

```
eg query evidence-freshness --graph <PATH> [--stale-only]
eg query evidence-freshness --data-dir <DIR> [--stale-only]
```

Reads from either a JSONL graph (`--graph`) or an embedded AletheiaDB store
(`--data-dir`).

---

## Shortest Workflow

```sh
# 1. Build a code graph (with history, so drift signals exist).
eg scan-history . --out history.graph.jsonl

# 2. … agents write observations citing code handles over time …

# 3. Which of my notes now stand on moved ground?
eg query evidence-freshness --graph history.graph.jsonl --stale-only
```

`--stale-only` returns only `drifted` + `unresolved` observations. When nothing
is stale, the result is reported with the stable diagnostic
`no_stale_observations` — never silently as success-with-nothing.

---

## Verdicts

| Verdict | Meaning |
|---------|---------|
| `current` | The cited code is unchanged since the observation's anchor. |
| `drifted` | The cited symbol/file changed after the observation's anchor. |
| `unresolved` | The cited handle no longer resolves (symbol removed/renamed or file deleted). |
| `untemporal` | The observation carries no commit, valid-time, or recording time to anchor a comparison. |

Verdicts are mutually exclusive and decided in this precedence: `unresolved`
(anchor-independent) → `untemporal` (no anchor) → `drifted` → `current`.

A retracted (tombstoned) observation is omitted entirely — a deleted note is no
longer current memory, matching the current-state reads of the other query
paths. Evidence links to non-handle codegraph records (a `Commit`/`Change` cited
by `EXPLAINS_CHANGE`) are valid links, not code handles, and are not classified.

### The anchor

The comparison anchor is, in order:

1. the evidence link's `as_of_commit`,
2. the evidence link's `target_git_commit`,
3. the observation's `valid_time`,
4. the observation's recording time (`observed_at` / `ingested_at`).

If none is present the verdict is `untemporal`. Most notes carry a recording
time even when they omit a commit and a valid-time, so "drifted since recording"
remains answerable rather than collapsing to `untemporal`.

A triple citation `(path, span, target_git_commit)` is resolved **at its anchor
commit**, scanning historical and tombstoned versions, and matches any code
handle — `Symbol`, `Module`, or `Import` — by span before falling back to the
whole file. If the cited symbol was later removed or renamed and a different live
symbol reused the same path/span, the verdict is `unresolved` for the original
identity rather than a silent re-point at the new occupant.

### The cited span

`cited_handle.span` is where the code was when the note saw it. That can differ from
where it is now, also for a `current` verdict. It is, in order:

1. the span that the evidence link recorded,
2. the span at the anchor commit,
3. the span at the last commit at or before the anchor time. Of commits with the same
   time, the last on their line counts. A note older than every version gets the
   oldest span.

### Liveness in a history graph

A handle is resolved against the **frontier** — the set of **tip commits**
(commits that are no other commit's parent: HEAD and any branch tips).
`scan-history` re-emits a full snapshot at every commit but writes no `Tombstone`
when a symbol is removed or renamed, so a handle present only at interior
(superseded) commits is treated as **gone**, not live: a citation to it is
`unresolved`, never a false `current`. Using tips rather than the latest
committer timestamp is robust to clock skew, rebases, and merged side branches —
HEAD is always a tip, so code at HEAD is never falsely `unresolved`. A
current-tree `scan` (no commits) has no tips and every present handle stays live.

The commit graph is read from every temporal record — `Commit`/`Change` nodes
included — not just code handles, so a HEAD commit that deletes the last code
file (no code-handle version, but still a `Commit` node) is correctly the tip and
citations to the removed code resolve to `unresolved`. For the same reason a
commit-anchored content comparison follows commit **ancestry** rather than the
timestamp: any descendant of the anchor commit (child, grandchild, …) is a later
code state even when a rebase or clock skew backdated it. Timestamps, when
compared, are ordered by parsed instant so mixed UTC offsets (`scan-history`
preserves Git's committer offset) compare correctly.

A `--data-dir` query reads the **superseded-inclusive** store view (the same
history surface as `eg query drift`), so the pre-change code version an
observation was anchored against is available for comparison even after later
scans. To uphold the read-only guarantee — opening the embedded engine
re-persists its on-disk index files — the store is copied to a throwaway
temporary directory and the copy is read, leaving the original byte-for-byte
untouched. Memory rows are collapsed to the current view: a retracted (tombstoned,
or restored-then-current) note and notes superseded by a `superseded_by` field, a
`SUPERSEDES` edge, or a `SUPERSEDES` evidence link are excluded, and re-ingested
duplicate rows are classified once.

### Known limitations

- **Multi-repo shared commit history.** Commit tips are partitioned **per owning
  repository** (issue #203): each commit is attributed to its repository through
  the deterministic containment topology `RepositoryIndex` already indexes
  (`Repository → CONTAINS → Commit`, code handles via
  `Repository → CONTAINS → File → DEFINES → …`), and tips are `all − parents`
  within each history. Liveness is then checked **within each handle's own owning
  repository**, not against the store-wide tip union: a commit that is one
  repository's HEAD stays a tip so its live HEAD code is never falsely
  `unresolved`, while a handle that exists only at a commit that is *interior* to
  its own repository is correctly `unresolved` even when another repository names
  that same SHA as its HEAD (a shared HEAD SHA no longer keeps a foreign repo's
  deleted handle live). A single-repository store — or a legacy store with no
  `Repository` node — is one `None` bucket whose tip set equals the previous
  global computation, so those reads stay byte-identical. This per-repository tip
  scoping now also governs **triple-only (path/span) citations** — the resolver
  that matches a citation carrying no `target_record_id` against the live frontier,
  and the anchored-lineage liveness check — so a span a symbol moved off of in one
  repository no longer resolves just because another repository names its interior
  SHA as a HEAD tip. Residual: a handle can only be scoped to its repository when it
  is attributable to a `Repository` node; an unattributable handle in a multi-repo
  store falls back to the global tip union.
- **Repeated current-tree `scan`s.** Liveness and content drift are derived from a
  transaction-time frontier for repeated current-tree full scans (issue #204),
  computed **per owning repository** and sourced from the repository/source-snapshot
  node's `valid_time` as well as code-handle `valid_time`s. Each non-temporal
  handle is pruned against **its own repository's** newest scan, so a shared store
  holding current-tree scans of several repositories taken at different times never
  prunes an older-scanned repo's live handle against a newer repo's frontier. A
  handle deleted between two scans (present only at an older snapshot, no commit and
  no tombstone) is `unresolved`, and a handle whose body changed across scans is
  `drifted`. Because the frontier also reads the re-emitted `Repository`
  (source-snapshot) node, a scan that deletes a repository's **last** file/symbol —
  emitting a fresh snapshot node but no code-handle version — still advances that
  repo's frontier and prunes the now-absent prior handle. History
  (`scan-history`) handles carry commit anchors and stay governed by the commit-tip
  frontier, unaffected. A handle whose repository is unattributable shares the
  `None` bucket, byte-identical to the previous global newest-scan behavior. This
  per-repository current-tree frontier now also governs **triple-only (path/span)
  citations**: a span the symbol occupied only at an older scan of its repository no
  longer resolves (it is not treated as frontier just for carrying no commit), so a
  citation to a since-moved current-tree location is `unresolved`.
  Residual: two scans whose `valid_time` collapses to the same instant cannot be
  ordered, so a deletion is only observable across scans with distinct
  `valid_time`s (a working-tree-only deletion at an unchanged HEAD keeps the
  committer-derived `valid_time` and is not detected); use `scan-history` when
  per-commit precision is required.
  Mixed history + current-tree handle (issue #405): when a single store combines
  `scan-history` output and repeated current-tree `scan` output for the **same**
  repo so that one stable handle carries **both** a commit-anchored version and a
  non-temporal current-tree version, that handle is now pruned on **both** axes,
  not exempted by either. Only PURE-history handles (every version commit-anchored)
  are governed solely by the commit-tip frontier; a mixed handle is live iff it is
  present in the latest state of **either** axis — a temporal version at one of its
  repository's **tip commits**, OR a non-temporal version at the **newest scan**. A
  symbol present at a tip commit stays `current` and a symbol present at the newest
  scan stays `current`; a symbol absent from **both** latest states (e.g. deleted
  by the latest scan without a tombstone while its only commit-anchored version sits
  at an interior commit) is `unresolved`. The two "latest" axes (a commit's
  committer date vs. a scan's wall-clock `valid_time`) have no reliable
  cross-ordering — rebases and clock skew mean #203 keys liveness on tips, not
  timestamps — so they are never ordered against each other; presence on either
  axis alone keeps the handle live, so a symbol at a tip commit is never a false
  `unresolved`. This shape is not produced by any single command — `scan` emits only
  current-tree handles and `scan-history` only commit-anchored handles; it arises
  only from hand-combining both outputs for one repo.
- **Retractions/deletions via the embedded `--data-dir` read.** Tombstone
  *activity* is decided from record order, which is write order for an append-only
  `--graph` file. The embedded `--data-dir` history-inclusive read re-emits a
  deleted non-temporal record after its tombstone, so a retracted observation or a
  deleted current-tree handle can be mis-handled there (classified/live instead of
  omitted/`unresolved`). The `--graph` path is correct. Tracked in #205.
- **Module body drift** — *detected since #206.* A node's content comparison
  hashes its summary, which embeds the normalized source body for **symbols** but
  is name-only for `Module` records. A module's stable ID is keyed on its
  qualified **name** only, so an inline `mod foo { .. }` whose body changes keeps
  the same ID. `Module` nodes therefore carry an additive `content_signature` — a
  compact BLAKE3 handle over the normalized body — folded into the content-hash
  trigger, so a module body change with an unchanged name/path is reported
  `drifted`. This holds end-to-end through **`scan-history`**: history replay
  stamps every Module record with the commit's temporal provenance and pushes it
  into the graph at each commit (the `CHANGED_IN`-edge gate is independent of
  temporal-history membership), so a module body edit across two commits surfaces
  as `drifted` from the real extraction pipeline — not only from hand-built
  fixtures (end-to-end regression:
  `scan_history_detects_inline_module_body_drift_end_to_end`). A store **upgraded
  across #206** may hold a legacy module version with `content_signature = None`
  (hashed summary-only) beside a post-upgrade rescan of the same body carrying
  `Some(sig)`; this one-sided-missing signature is treated as **unknown** and
  compared summary-only, so a byte-identical body is not reported as a false
  `drifted`. Both-present and both-absent comparisons are byte-identical to the
  pre-fix decision. Residual: an out-of-line `mod foo;` declaration hashes only
  `mod foo;`, so a body change in the *target* file surfaces via that file's own
  symbol records (not the `mod` node); and semantic-drift records still skip
  `Module` (a separate embeddings mechanism). Removal/rename remains correctly
  `unresolved`.
- **Import body drift** — *surfaces as a handle-identity change, NOT `drifted`.*
  An `Import` node's stable ID already encodes its full trimmed `use …;`
  declaration (the whole path, not the bound leaf), so **any** body change (glob
  expansion, added `as` alias, added path segment) mints a **different** record
  ID. The two versions never share an ID for a content signature to be compared
  within, so `Import` nodes intentionally carry **no** `content_signature`. A
  citation to the old import handle resolves `unresolved` (the handle is absent
  from the frontier), never `drifted` (end-to-end regression:
  `import_body_change_is_a_handle_identity_change_end_to_end`).

### Trigger sources (reused, never re-derived)

Drift is read from signals the graph already stores, anchored to the **cited
handle** — a sibling symbol changing under the same file never flags a neighbor:

- **`drift_record`** — a semantic-drift record (issue #55) whose
  `prior_record_id` (or `DRIFTS_PRIOR` edge target) equals the cited record ID
  and whose later measurement post-dates the anchor — or whose `before` commit is
  exactly the anchor commit. Triggering handle: the drift record ID + later
  commit.
- **`content_change`** — a later code-graph version of the *same* cited record ID
  (same handle, distinct `temporal.git_commit`) whose content hash differs from
  the anchor version. Triggering handle: the later commit + content hash.
- **`handle_removed`** — the cited handle survives only as a tombstone.
  Triggering handle: the tombstone record ID.
- **`handle_absent`** — the cited handle resolves to nothing in the store.

---

## Response shape

```json
{
  "ok": true,
  "stale_only": false,
  "counts": { "current": 2, "drifted": 2, "unresolved": 1, "untemporal": 1 },
  "diagnostic": "freshness_verdicts",
  "verdicts": [
    {
      "observation_id": "agent_memory:v1:…",
      "kind": "Observation",
      "verdict": "drifted",
      "freshness_lead": "evidence basis moved since the observation's anchor; a reason to re-verify, not proof the note is wrong",
      "provenance": {
        "agent_id": "agent_1",
        "session_id": "sess_1",
        "observed_at": "2026-02-01T00:00:00Z",
        "confidence": "0.9"
      },
      "cited_handle": {
        "target_record_id": "codegraph:v…",
        "repo_relative_path": "src/query.rs",
        "span": { "start_byte": 0, "end_byte": 100, "start_line": 30, "end_line": 40 },
        "anchor_commit": "commit_a",
        "anchor_valid_time": "2026-01-01T00:00:00Z",
        "relation": "OBSERVES",
        "target_domain": "codegraph"
      },
      "triggering_handle": {
        "kind": "drift_record",
        "drift_record_id": "semantic:v1:…",
        "after_git_commit": "commit_b",
        "after_valid_time": "2026-01-02T00:00:00Z"
      }
    }
  ]
}
```

### Trust separation

The verdict attaches to the observation's **evidence link**, never to the
deterministic code fact. A code fact is never rewritten, hidden, or marked stale
by this workflow, and an observation is never promoted to source truth.

### Safety: no raw payloads

Output never includes raw transcript text, command output, patch hunks,
issue/PR bodies, environment values, or tokens. Only record IDs, hashes,
handles, spans, confidence, and redaction markers are emitted. The observation's
raw `text` body is never surfaced.

---

## When to use this versus other tools

| Reach for | When you want |
|-----------|---------------|
| **`eg query evidence-freshness`** (this) | Whether an **agent note's cited code** has moved since the note was recorded — batch "which of my notes are now stale?" |
| `eg query memory` (#64) | The **evidence behind a memory claim**: provenance, support, author-written contradictions/supersessions. It surfaces *existing* supersession records; it does not *compute* drift-based link staleness. |
| `eg freshness` (#82) | Store-vs-working-tree freshness for **code facts** (does the store match the tree?). It excludes memory and per-symbol re-resolution. |
| Extraction completeness (#87) | Whether a **symbol or file scan scope** succeeded without unparsed syntax errors or macro blocks (`complete`/`partial`). |
| `eg query drift` (#55) | The largest **code-only** semantic drifts, ranked by score, when an external producer supplied drift records (no `eg` command writes them). It says nothing about which memory cited that code. |
| `git blame` / `git log -L` | Manual, per-file archaeology of when specific lines changed — no link from a note to the code, no trust separation, no batch answer. |
| `rg` | Fast recursive **text** search when you know where to look. |

`git blame` + manual date comparison is the honest substitute and the real bar:
a maintainer *can* check whether the lines a note cited have changed since a
date, but it is per-file manual work with no link from the note to the code and
no batch "which of my notes are now stale?" answer. Egregore already stores both
the observation's anchor and the drift; this workflow is the small deterministic
join that closes the loop — and it remains a freshness lead, not a truth verdict.

---

## Scope

This slice consumes existing agent-memory, evidence-link, semantic-drift,
temporal-selector, repository-identity, redaction, and schema-version contracts.
It introduces no new graph domain, drift algorithm, importer, edge vocabulary,
trust class, hosted service, LLM-generated answer, or memory-mutation workflow.
Detecting and labelling is the whole job — auto-invalidating, deleting,
rewriting, superseding, or re-pointing stale memory is explicitly out of scope
(supersession authoring stays with #50/#64).

### Citation forms

Both citation forms are scanned: inline `evidence_links` on the observation node,
and standalone graph edges from the observation to a code handle
(`OBSERVES`, `MENTIONS_SYMBOL`, `TOUCHED_FILE`, …). Edge-backed citations are
synthesized into freshness inputs only when the edge target resolves to a code
handle, so a `Commit`/`Change` citation (`EXPLAINS_CHANGE`/`CHANGED_IN`) or a
cross-domain edge is never mis-reported as a stale handle. An inline link and a
duplicate edge to the same handle at the same anchor are classified once, and a
tombstoned or superseded citation edge is skipped.

### Known limitations

- **Module content** — *body drift detected since #206.* `Module` node summaries
  are name-only, so the summary alone cannot observe a body change, yet the
  module's stable ID is keyed on its qualified name only (an inline-body edit
  keeps the ID). `Module` nodes therefore carry an additive `content_signature`
  (a compact BLAKE3 handle over the normalized body) that is folded into the
  content-hash trigger, so a change *inside* an inline module that leaves the name
  intact is detected as `drifted` — including end-to-end through `scan-history`,
  whose replay pushes each Module version with temporal provenance. A mixed
  pre-/post-upgrade store (a legacy `content_signature = None` version vs a
  post-upgrade `Some(sig)` version of the same body) treats the one-sided-missing
  signature as unknown and compares summary-only, so no false drift is reported
  from the schema upgrade alone. Residual gaps: an out-of-line `mod foo;` only
  signs `mod foo;` (the external file's own symbol records carry its body), and
  semantic-drift records still skip this kind. Removed handles remain correctly
  `unresolved`.
- **Import content** — *body change surfaces as `unresolved`, not `drifted`.* An
  `Import` node's stable ID already encodes its full trimmed `use …;` declaration,
  so any body change (glob expansion, `as` alias, added path segment) mints a
  different record ID. `Import` nodes therefore carry **no** `content_signature` —
  it could never be the drift trigger, since the two versions never share an ID.
  A citation to the old import handle resolves `unresolved` (handle absent from
  the frontier), never `drifted`.
- **Span relocation.** A symbol moved without any content change (e.g. lines
  inserted above it) is **not** treated as drift: the observation about what the
  code does is still accurate, and flagging pure relocations would manufacture
  false positives. A citation that recorded a span keeps it. One that names a record
  ID gets [the span that the note saw](#the-cited-span).
