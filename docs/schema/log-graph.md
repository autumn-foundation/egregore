# Log-Signature Domain Schema - v3

Runtime log observations (issues #319 / #320). `schema_version` = `3`. Domain
prefix `log:v3:`. Version history, each a `breaking` bump per
[`schema-versioning.md`](schema-versioning.md):

- **v1 → v2** (issue #361): source-aware `LogOccurrenceBucket` identity.
- **v2 → v3** (issues #362 / #364): two additive capabilities in one bump —
  **#362** persists repository attribution as a retrievable `repository_id`
  field on all four log payloads (previously the repository identity was only
  hashed into the stable IDs, never serialized), and **#364** adds a sorted
  `occurrence_timestamps` list to `LogOccurrenceBucket` so window counts can be
  bounded endpoint-exactly at an arbitrary commit instant. Both new fields are
  `#[serde(default)]`, so a legacy `log:v2:` record that lacks them still
  deserializes and degrades honestly (empty attribution / no per-occurrence
  data) — a deliberate divergence from #361's required-field stance.

The version prefix flips (`log:v2:` → `log:v3:`), so v3 and v2 IDs for the same
logical record never collide; **re-scan is the remedy** to regenerate every log
record under v3 with attribution and per-occurrence timestamps populated.
Re-scan into a **fresh** `--data-dir` (or a new `--graph` file): the hash tail
does not change with the prefix, so a v3 re-scan ingested beside the old v2
records is a second record for the same signature, and `eg query log-deltas`
reports it twice (two rows, `log:v2:<hex>` and `log:v3:<hex>`, on both read
paths; ADR 0017).

The `scan-logs` command ([`docs/cli/scan-logs.md`](../cli/scan-logs.md)) is the
producer. Records are deterministic, filesystem-local, and redaction-safe. Raw
log text never enters the graph — record IDs and content hashes are one-way
BLAKE3 digests, and the only message-derived text stored is a bounded,
post-redaction excerpt.

## Trust class invariant

All four node kinds map to the trust class **`runtime_observation`**. A log
signature is the producing program's own claim about its execution,
deterministically parsed but **never verified**. A `runtime_observation` is
never `source_fact` (code-graph) and never `verification_evidence`. Deterministic
parsing does **not** upgrade the claim's trust. A zero count is not a proof of
correctness.

## Node kinds

| Kind | One-line definition |
|------|---------------------|
| `LogSource` | One captured log file: its repo-relative path (`<PATH>/<file name>` for a log outside the repository), format, artifact hash, and total line count. |
| `ErrorSignature` | A deduplicated error fingerprint — one per distinct `template-v1` normalization — with severity, redacted template excerpt, and total occurrence count. |
| `LogEvent` | A bounded exemplar occurrence of a signature (capped, see below). |
| `LogOccurrenceBucket` | An hourly occurrence count for a signature. |

### Payload fields

Carried in one boxed `log` field on the node (mirrors the `dependency`
payload), serialized internally-tagged on `log_kind`.

Since **schema v3** (issue #362) **every** log payload variant carries a
`repository_id` field — the computed repository identity, byte-identical to the
`Repository` record ID that a `--repo` selector resolves to and to the value
already hashed into the record's stable ID. It is `#[serde(default)]`: a legacy
`log:v2:` record deserializes it as the empty string (unattributed). See
[Repository attribution](#repository-attribution-schema-v3-issue-362).

- **`LogSource`**: `repository_id`, `source_relative_path`,
  `source_format_version` (`plain-v1` | `jsonl-v1`), `source_artifact_hash`
  (BLAKE3 of the **newline-normalized** file bytes — the idempotency anchor),
  `line_count` (every logical line, including info/debug noise).
- **`ErrorSignature`**: `repository_id`, `fingerprint_algorithm`
  (`template-v1`), `template_excerpt` (redacted, ≤200 chars), `severity`
  (`fatal` | `error` | `warn`), `occurrence_count`, `first_seen`, `last_seen`,
  and (issue #322) an optional `frames` array of structured, redaction-safe
  backtrace frames captured at scan time. Each frame carries `frame_index`
  (zero-based backtrace position) and optional `module_path`, `file_path`
  (repo-relative or generalized external-toolchain form), and `line`. `frames`
  is absent when no backtrace was parsed, capped at 64 frames, and each
  module/file text is bounded to 200 chars. **Frames are non-identity** — see
  the identity table. They are captured **because** `template-v1` normalization
  rewrites file paths to `<PATH>` and drops long backtraces past the excerpt
  bound, so the structured frames preserve the resolvable frame data the
  excerpt cannot.
- **`LogEvent`**: `repository_id`, `event_excerpt` (redacted, ≤200 chars),
  `event_content_hash`, `source_line`, `severity`.
- **`LogOccurrenceBucket`**: `repository_id`, `bucket_start` (RFC 3339 UTC,
  hour-floored), `bucket_width` (`1h`), `occurrence_count`, `source_id`
  (issue #361 — a `log:v<N>:` handle to the owning `LogSource`, a required
  identity input), and (issue #364) `occurrence_timestamps` — the sorted list
  of full-precision (fixed-width nanosecond) RFC 3339 UTC per-occurrence
  instants that fell in the bucket's hour.
  When populated (schema v3) its length equals `occurrence_count`; it is
  `#[serde(default)]` and empty on a legacy `log:v2:` bucket. It is **not** an
  identity input (the bucket ID preimage is unchanged); it exists so a consumer
  can bound a per-window count endpoint-exactly at an arbitrary commit instant
  instead of counting the whole hour. See
  [Per-occurrence timestamps](#per-occurrence-timestamps-schema-v3-issue-364).

## Edge labels

Structural (emitted by `scan-logs`):

| Label | Wire string | From → To |
|-------|-------------|-----------|
| `FingerprintedAs` | `FINGERPRINTED_AS` | `LogEvent` → `ErrorSignature` |
| `CapturedFrom` | `CAPTURED_FROM` | `ErrorSignature` / `LogEvent` → `LogSource` |
| `Aggregates` | `AGGREGATES` | `LogOccurrenceBucket` → `ErrorSignature` |

Evidence-link:

| Label | Wire string | Purpose |
|-------|-------------|---------|
| `FrameResolvesTo` | `FRAME_RESOLVES_TO` | A backtrace frame resolves to a code-graph `Symbol` / `File` / `Diagnostic` (issue #322, emitted by `eg resolve-frames`). |
| `EmittedDuring` | `EMITTED_DURING` | An `ErrorSignature` was emitted during an agent run / command (issue #323, emitted by `eg link-logs`). FROM `ErrorSignature` (log) TO `AgentRun` / `AgentTurn` (agent_memory) or `CommandRun` (verification). |

`FRAME_RESOLVES_TO` and `EMITTED_DURING` are valid evidence-link labels;
`FINGERPRINTED_AS`, `CAPTURED_FROM`, and `AGGREGATES` are structural. None of the
five is a code-graph topology label.

### `FRAME_RESOLVES_TO` edge fields (issue #322)

A `FRAME_RESOLVES_TO` edge runs `ErrorSignature` → target and carries two
optional fields (present only on this edge kind):

- `frame_index` — the zero-based backtrace position of the resolved frame.
- `frame_resolution` — a value from the **closed, stable** set:

  | Value | Meaning | Target |
  |-------|---------|--------|
  | `resolved` | The frame's `file:line` (or module-path name) matched exactly one in-repo `Symbol`. | that `Symbol` |
  | `ambiguous` | Two or more in-repo `Symbol`s matched; **every** candidate gets its own edge (no silent pick). | each candidate `Symbol` |
  | `path_only` | The frame's file exists but no enclosing symbol contains the line (optimized-out / macro-generated frame). | the `File` node |
  | `unresolved` | The frame names a repo-relative path absent from the resolved view (deleted / renamed). | a `Diagnostic` marker carrying the redacted frame text |

  A frame into the standard library or a dependency is classified **`external`**
  in a per-signature tally and mints **no** edge; `external` is therefore not a
  member of the on-edge enum. Modeled verbatim on `CallResolution` (issues
  #152/#134): a frame handle is never silently bound to an invented target.

Each edge is mirrored by an `EvidenceLink` (relation `FRAME_RESOLVES_TO`) on the
source `ErrorSignature` node; the two representations agree at write time.

The edge carries no `temporal`: it names the target record, not one version of
it. A store that holds the target at several commits links the edge to the
newest one (issue #766). The link's `target_git_commit` is the commit of the
version that the frame was matched against.

### `EMITTED_DURING` edge fields (issue #323)

An `EMITTED_DURING` edge runs `ErrorSignature` → an agent run / command and
carries one optional field (present only on this edge kind):

- `basis` — the correlation basis, a value from the **closed, stable** set. An
  `EMITTED_DURING` edge is **never** emitted without a basis:

  | Value | Meaning | Confidence |
  |-------|---------|------------|
  | `content_hash_join` | The `LogSource` the signature was `CAPTURED_FROM` carries a `source_artifact_hash` equal to a `CommandRun`'s captured stdout/stderr `OutputHandle.hash` (exact BLAKE3 byte equality). Deterministic and inherently within-repository. | `1.0` |
  | `temporal_correlation` | The signature's representative valid time (`last_seen`, falling back to `first_seen`) falls inside an `AgentRun` / `AgentTurn` window `[started_at, finished_at]` (± the linker's `--tolerance`) for the **same repository**. A correlation lead, never causation. Overlapping runs each mint their own edge. | `0.5` |

  Confidence is carried in the edge's `confidence` field. `temporal_correlation`
  is repository-guarded: the signature's `LogSource` must recompute to the single
  `Repository` anchor (see [`link-logs.md`](../cli/link-logs.md) → *Repository
  boundary*); `content_hash_join` needs no guard (byte equality is inherently
  within-repo).

Each edge is mirrored by an `EvidenceLink` (relation `EMITTED_DURING`) on the
source `ErrorSignature` node; the two representations agree at write time. Task
linkage additionally reuses `REFERENCES_TASK` (`ErrorSignature` → `Task` /
`GitHubIssue` / `LocalTask`) with no new project-facing label. An
`EMITTED_DURING` edge is a correlation lead — never causation, root cause, or
blame.

## Stable-ID identity

IDs are `log:v3:<blake3>` over the NUL-joined identity parts below (content is
hashed verbatim — no lowercasing). The **producer envelope and its version
fields are never identity inputs**, so two binary versions over identical input
mint identical IDs. Line endings are normalized (`\r\n`/`\r` → `\n`) before
hashing, so CRLF and LF checkouts yield identical IDs.

| Kind | Identity parts | Non-identity inputs |
|------|----------------|---------------------|
| `LogSource` | `repository_id`, `source_relative_path`, `source_artifact_hash` | `line_count`, capture/transaction time, producer |
| `ErrorSignature` | `repository_id`, `fingerprint_algorithm`, `normalized_template`, `severity` | `occurrence_count`, `first_seen`, `last_seen`, **`frames`**, producer, capture time |
| `LogEvent` | `repository_id`, `signature_id`, `event_valid_time`, `event_content_hash` | `source_line`, byte offsets, producer, capture time |
| `LogOccurrenceBucket` | `repository_id`, `signature_id`, `bucket_start`, `bucket_width`, `source_id` | `occurrence_count`, producer, capture time |

`normalized_template` is the `template-v1` fingerprint **after** redaction, so a
secret never enters the fingerprint hash preimage.

For a panic as Rust 1.73 and later print it, the template covers the message
below the header too (issue #765; see
[Multi-line events](../cli/scan-logs.md#multi-line-events)). Only the IDs of
those signatures, and of their events and buckets, changed;
`LOG_SCHEMA_VERSION` stays 3 because the record shape and every other ID did
not.

Since **schema v2** (issue #361) `LogOccurrenceBucket` identity is **source-aware**:
the owning `LogSource` (`source_id`) is folded into the bucket's stable ID and
carried as a required, citable payload field. Two distinct sources (e.g. two app
instances) observing the same signature in the same hour therefore mint **distinct**
bucket IDs whose per-source counts **sum** via per-signature aggregation, while a
genuine **rescan** of identical bytes mints the **same** bucket ID and **collapses**
as a duplicate. This is what lets downstream consumers tell "rescan (count once)"
apart from "distinct sources (sum)" — a bucket ID collision is now always a rescan.

The **schema v3** additions (`repository_id`, `occurrence_timestamps`) are
**non-identity** — every identity part above is unchanged, so a v3 record's
`<blake3>` preimage is identical to what a v2 record would produce; only the
`log:v3:` prefix (from the bumped `LOG_SCHEMA_VERSION`) makes the full ID differ.

### Repository attribution (schema v3, issue #362)

Every log payload carries a `repository_id` field equal to the computed
repository identity — byte-identical to the `Repository` record ID that a
`--repo <selector>` resolves to. Because `repository_id` was always an identity
input for every log ID, storing it changes **no** preimage; it makes the
attribution **retrievable** at read time rather than only hash-encoded.
`RepositoryIndex::owner_of(<log-record-id>)` now resolves from this field, so
[`eg query log-deltas --repo`](../cli/log-deltas.md) filters log signatures by
repository in a shared multi-repository store: a signature attributed to a
different repository is soundly excluded rather than bled in. A legacy `log:v2:`
record deserializes `repository_id` as the empty string (unattributed);
`owner_of` returns `None` for it, and under a set `--repo` it is **excluded**
(conservative — it cannot be proven in-repo), disclosed by a shrunken residual
caveat. `scan-logs` mints **no** `Repository` node, so this field — not a
containment edge — is what carries attribution even in a standalone log graph.

### Per-occurrence timestamps (schema v3, issue #364)

Each `LogOccurrenceBucket` retains, in addition to its aggregate
`occurrence_count`, the sorted list of RFC 3339 UTC per-occurrence instants
that fell in its hour (`occurrence_timestamps`, length == `occurrence_count`
when populated). These preserve the input's **full sub-second precision** in a
canonical fixed-width nanosecond RFC 3339 UTC form (e.g. `…T12:30:00.900000000Z`;
an occurrence with no fractional part is `…T12:30:00.000000000Z`), so the
endpoint-exact claim is honest even against a whole-second commit endpoint — a
`12:30:00.900` occurrence stays **after** a `12:30:00` endpoint rather than
snapping onto the second boundary (issue #364, Codex P2). The fixed width keeps
a lexical sort equal to the chronological instant order. This is the minimal
scheme that answers an **arbitrary** commit instant exactly: a consumer counts
only the timestamps at or before the endpoint (compared by parsed UTC instant),
so a bucket straddling a mid-hour endpoint is no longer counted whole. A legacy `log:v2:` bucket has an
empty `occurrence_timestamps` and falls back to the hour-bucket-granular rule
for that bucket (see [`log-deltas.md`](../cli/log-deltas.md) → *Occurrence
counts*). Timestamps only — redaction-safe, never raw log text.

## Aggregation storage design

Per-log-line nodes are a **non-goal**. Storage is signature-centric:

- One `ErrorSignature` per distinct fingerprint aggregates all its occurrences
  (`occurrence_count` = the raw count — 1000 identical panics → one signature).
- Volume over time is stored as hourly `LogOccurrenceBucket` counts, not
  per-line nodes.
- Concrete instances are represented by a capped set of **exemplar** `LogEvent`
  nodes — at most **5** per (signature, source), chosen in canonical order
  `(event_valid_time, event_content_hash, source_line)`. Exceeding the cap
  emits a machine-readable `exemplar_cap_reached` diagnostic with the dropped
  count — never a silent drop.

## Temporal

`valid_time` = the parsed event timestamp with
`valid_time_source = log_event_timestamp`; a timestamp-less line falls back to
the transaction time with `inferred_from_transaction_time`. A
`LogOccurrenceBucket`'s `valid_time` is its hour-floored `bucket_start`;
timestamp-less occurrences bucket under the transaction-time hour. No wall clock
enters IDs or canonical output. See
[`temporal-selectors.md`](temporal-selectors.md).

## Redaction

Redacted fields: `ErrorSignature.template_excerpt`, `LogEvent.event_excerpt`,
and (issue #322) each `ErrorSignature.frames[].module_path` / `file_path` plus
the redacted frame text on any `unresolved` `Diagnostic` marker. The v1
redaction policy ([`redaction.md`](redaction.md)) runs on the normalized
template and on every frame's module/file text; a frame `file_path` is
additionally normalized to a repository-relative form (or truncated from a
recognized external-toolchain anchor such as `/rustc/` or `/registry/`) so no
absolute host path or username enters the graph. Any other frame path (an
absolute path outside the scanned root, a drive path, a `..` escape, a `~user`
home) is stored as the template-v1 token `<PATH>`; the frame keeps its index,
module and line and resolves `unresolved`. A `LogSource` for a log file outside
`--repo-path` stores `<PATH>/<file name>` as its path (issue #604), never the
host directory; that value is also its identity input. `LOG_SCHEMA_VERSION`
stays 3: the record shape and in-repo IDs do not change, and only the IDs of
outside logs do. A record whose excerpt carries
a `<REDACTED:…>` marker sets `redaction_policy_version`. Excerpts and frame
text are bounded to 200 characters. Output carries only IDs, hashes,
severities, counts, paths, bucket boundaries, frames, and markers — never raw
payload beyond the bounded post-redaction excerpts.

## Producer

`producer_kind = log_importer` with required `producer_components`:
`importer_schema_version`, `source_format_version`, and `fingerprint_algorithm`
(`template-v1`). See [`producer-version.md`](producer-version.md).
