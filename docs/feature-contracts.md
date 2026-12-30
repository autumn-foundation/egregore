# Feature contracts reference

Detailed behavioral contracts for each shipped Egregore surface, moved verbatim
from `CLAUDE.md` so the agent guide stays short. Each section names the issue
that introduced it and links the per-command doc under `docs/cli/`, which is
the primary reference. Issue numbers (`#NNN`) refer to the upstream
`autumn-foundation/egregore` tracker.

## Semantic search

### `eg query semantic --under` (#198)

`eg query semantic <query> --under <prefix>` scopes semantic code search to a
repo-relative directory prefix (issue #198), reusing the #83 SEGMENT-AWARE prefix
matcher so `src/alpha` matches `src/alpha/foo.rs` but never `src/alphabet/x.rs`
(the trailing-slash and bare forms resolve identically). The scope filters the
full candidate pool BEFORE the `--limit` top-N cap, so `--limit N` returns the N
best IN-SUBSYSTEM hits, not N global hits filtered down to fewer; it composes
with `--repo` and `--limit`, and each row keeps the stable
`record_id`/`score`/`name`/`repo_relative_path`/`span` contract. Output is
deterministic (byte-identical across runs on an unchanged store). A
malformed/empty prefix exits 1 with a machine-readable `malformed_under_prefix`
diagnostic on stdout; a valid prefix matching zero embedded nodes exits 2 with a
"scoped, no matches" stderr message worded distinctly from the "no semantic
index" message. `--under` is a local-CLI surface and cannot be combined with
`--daemon`. See `docs/cli/query.md`.

### Embedding-index identity gate (#104)

`eg query semantic` REFUSES to answer when the query embedder does not
demonstrably share the store's vector space (issue #104). The semantic index
stores only vectors plus a dimension, and two different models can share a
dimension, so a dimension check alone lets a model swap, cache change, or version
bump produce a cosine ranking computed ACROSS INCOMPATIBLE VECTOR SPACES and
return it as a confident answer. Every `--embed` write path (`eg ingest`,
`eg refresh`, `eg watch`) now persists ONE semantic-domain `EmbeddingModel` node
carrying the producing model's full identity (provider/name/version/dim/
content_hash) — the EXISTING semantic-drift `EmbeddingModel` vocabulary and node
kind, in an additive `embedding_model` node payload; no new node kind, edge
label, or trust class. The record ID is FIXED (one store = one vector index = one
identity), so re-embedding SUPERSEDES it rather than accumulating a second,
unremovable record (`eg forget` refuses every semantic-domain record and
`eg forget-repo` never evicts a repo-agnostic one, so an accumulated second
identity would be UNRECOVERABLE). What prevents a mixed-model index is instead a
WRITE-TIME refusal: `--embed` into a store whose index was built by a DIFFERENT
model exits nonzero with `embedding_index_identity_conflict` BEFORE writing
anything, so the natural in-place fix after a version bump (`eg refresh --embed`)
reports a clear refusal instead of quietly blending two vector spaces and
reporting success. Same-model re-embedding is allowed and idempotent (`+1` to the
ingest counts on a first `--embed`). The gate
runs BEFORE the query is embedded (a refusal costs no model load), and applies to
all three local embedded lanes (`semantic`, `semantic-memory`,
`semantic-context`), and to the daemon `semantic_search` verb, `--daemon`, and
MCP `search_code` (#59/#53; see "Daemon and MCP semantic search" below).
Verdicts are a closed set with distinct stable codes and distinct nonzero exit
codes: `embedding_identity_unrecorded` (7 — index present but no recorded
identity, reported UNVERIFIABLE, never assumed compatible),
`embedding_identity_ambiguous` (8 — several distinct recorded models),
`embedding_dimension_mismatch` (9), and `embedding_model_mismatch` (10 — SAME
dim, different model, the silent-failure case). A matching identity returns
results EXACTLY as before (no change to ranking, scores, ordering, or output
schema); a store with NO vector index at all is NOT an identity failure and keeps
the documented exit-2 "no embeddings" outcome — which the gate now emits before
the model loads, replacing a pre-existing opaque engine error at exit 1. The
three exit-2 empty outcomes carry distinct stable codes prefixing the stderr line
(`semantic_index_absent:` / `no_semantic_matches:` / `scoped_no_match:`), since
`eg query` lanes leave stdout empty on exit 2. Refusal output is allow-list only
(provider/name/version/dim/content_hash, dimensions, `query_dimensions`,
`indexed_models`, `differing_fields`, code, remedy) — never model bytes, vectors,
indexed source text, or the query string — and every identity VALUE is
control-character-sanitized and length-capped
(`IDENTITY_FIELD_MAX_CHARS`) before rendering, because values read back from a
store are operator/attacker-controlled even though the field NAMES are
allow-listed. A dimension mismatch discloses EVERY recorded identity, never a
silent first pick. Output is byte-identical across runs. The remedy always names
re-ingest into a FRESH `--data-dir`, never editing the store; Egregore never
chooses, downloads, switches, or auto-upgrades a model, and never re-embeds on
mismatch. HONEST LIMIT: `content_hash` is always the literal `unknown` (the
provider boundary does not expose model bytes to this crate), so a Hugging Face
CACHE CHANGE that resolves the same model id to different weights produces a
byte-identical identity and is NOT detected; `provider`/`name` are compile-time
constants, so the field that varies in practice is `version`, which pins the
PRODUCING BINARY — upgrading `eg` therefore requires re-ingesting `--embed`
stores, deliberate per the issue's "any identity field" contract. (That
`unknown` holds for the BUILT-IN default model only: since the
one-model-one-identity fix, every model ever named by `--embed-model`, an
`[embeddings].model` pin, or `eg re-embed` resolves through ONE function,
`reembed::resolve_embedding_model`, shared by every `--embed` write path,
`eg re-embed`, and `eg query semantic --embed-model`. The built-in default keeps
the built-in identity (`aletheiadb_re_export`, `unknown`) whether defaulted or
named explicitly; any other model must be available LOCALLY — never downloaded,
on any path; missing → `embedding_model_unavailable_locally`, exit 12, before the
store is created — and records provider `huggingface`/`local`, the resolved id
(`local/<slug>` for a directory), and the BLAKE3 of its weights. Before the fix
every write recorded the built-in scheme under any name, so querying a store with
the exact non-default model that built it refused with exit 10; such a store is
rewritten in place by `eg re-embed --model <it>`. `eg init`'s pre-scan name
checks compare the canonical `reembed::canonical_model_name`, not the raw spec.) `--daemon`
applies the same gate (#59/#53). Read the indexed identity with `eg inspect --data-dir` (new
`semantic_index` block: `index_present`, `index_status`, `index_artifacts`,
`index_dimensions`, `identity_recorded`, `indexed_models`). See
`docs/cli/semantic-index-identity.md`.

### `eg query semantic --tx-as-of` (AletheiaDB 0.3.0)

`eg query semantic <query> --tx-as-of <instant>` answers semantic search AS THE
STORE KNEW IT at an RFC 3339 instant on the store's own COMMIT CLOCK (when each
record version was physically written into this data dir — NOT the record-body
`transaction_time`/`ingested_at` other `--tx-as-of` lanes read, and NOT valid
time). It is the reason for the `AletheiaDB` 0.3.0 bump: upstream issue #3888 /
ADR-0063 made `enable_temporal_vector_index` REBUILD its snapshots from history,
so the temporal vector index now covers an existing store's past and survives a
reopen (before 0.3.0 it was in-memory only and started empty at every open).
Ranking comes from the temporal index's snapshot at the instant (so vectors a
later `eg re-embed` overwrote in place still rank), and EVERYTHING else is read
as of the instant too: the adapter's transaction-time read mode
(`EmbeddedAletheiaSink::open_unleased_as_of`, `read_as_of`) routes every node and
edge read through `get_node_at_time`/`get_edge_at_time`, so record versions,
tombstones (a record retracted after the instant still ranks), rows, repository
attribution, and the `#104` identity are all historical. The identity gate
therefore compares against the model that built the store AT the instant — after
`eg re-embed --model B` the present answers only B and the past only the original
model (`--embed-model <it>`). Output adds one leading
`{"as_of":{tx_as_of,clock:"store_commit_clock",temporal_snapshots,disclaimer}}`
line ahead of the unchanged contract; byte-identical across runs (snapshots are
rebuilt from commit timestamps, never the wall clock). Added outcomes:
`invalid_timestamp` exit 1; `semantic_index_absent_as_of:` exit 2 (nothing
embedded yet at the instant, worded distinctly from never-embedded);
`temporal_index_coverage_exceeded` at NEW exit 15 (embedded nodes existed then
but the rebuilt index holds no vectors there — upstream snapshots only the newest
10 000 vector-changing commits, replays only hot history, and skips vectors a
dimension-changing re-embed made unfit — never reported as "nothing matched").
The lane NEVER writes the operator's store and nothing on the write path enables
the temporal index: an enabled index persists a sidecar that `AletheiaDB`
rebuilds at EVERY later open, so the lane copies the store to a temp dir, enables
it there, and returns its exit code (never `process::exit` mid-flight) so the
copy is always removed. Also served over `--daemon` and MCP `search_code`
(#59/#53, below); not on `semantic-memory`/`semantic-context` yet; each query
pays a store copy plus an in-memory rebuild. See
`docs/cli/semantic-index-identity.md`.

### Daemon and MCP semantic search: identity gate and transaction time (#59/#53)

The daemon `semantic_search` verb used to check only the vector WIDTH, so a
store indexed by a different model of the same width returned a confident
ranking over `--daemon` and MCP that the embedded lane refused. It now runs the
embedded lane's full #104 verdict. The client declares the embedder's identity
in `params.query_identity` (`{provider,name,version,dim,content_hash}`;
`eg query semantic --daemon` and `search_code` always send it; `dim` must equal
the vector length or the request is `bad_request`). A client that sends none
is gated as the built-in default model at the vector's width — the old
behavior's implicit assumption — and the result discloses
`query_identity_basis: "assumed_default"` (`"declared"` otherwise); the
provenance envelope names the identity that was gated. Refusals are 422 with
the daemon's wire codes: `missing_semantic_index`, `semantic_index_unreadable`,
`incompatible_embedding_dimension` (unchanged), plus NEW
`embedding_identity_unrecorded`, `embedding_identity_ambiguous`,
`embedding_model_mismatch`. Every refusal carries `error.details`: the embedded
lane's own refusal object (allow-list only, identity values
control-sanitized and length-capped). `eg query semantic --daemon` prints it as
the stdout envelope with the embedded lane's exit code (7/8/9/10/11/15), so a
`--daemon` refusal is byte-identical to a local one; MCP `search_code` returns
it verbatim as the error envelope. The old `--daemon` stderr "does not apply the
gate" note is gone, and `--embed-model` now works with `--daemon` (the model
runs locally; its identity travels with the vector).

`as_of.transaction_time` is accepted on `semantic_search` (and `--tx-as-of`
over `--daemon`, `tx_as_of` on `search_code`). Under its read lock the daemon
persists its indexes and copies the store into a private self-reclaiming
directory, releases the lock, and runs the same ladder as the local lane on the
copy: absent/unreadable index as today; NEW 422 `semantic_index_absent_as_of`
(nothing embedded at the instant; the CLI keeps exit 2); the identity gate
against the identity recorded AT the instant; NEW 422
`temporal_index_coverage_exceeded` (details carry the local envelope; CLI exit
15). A success adds a `tx_as_of` object to the result — the same
`{tx_as_of,clock,temporal_snapshots,disclaimer}` disclosure, which the CLI
prints as its leading `as_of` line and MCP adds to the payload. A malformed
instant is 400 `bad_request` (field `as_of.transaction_time`); the CLI and MCP
validate it first (`invalid_timestamp`). `as_of.valid_time` on
`semantic_search` is now refused with 501 `not_implemented` instead of being
silently ignored. Clients raise the read budget to
`SEMANTIC_AS_OF_BUDGET_MS` (25 s) for as-of calls. HONEST LIMITS: the copy holds
the daemon's read lock, so writes wait for it; an encrypted store is refused
(501) because the copy is opened without key material; a declared identity is
the client's claim (checked against the vector width and the recorded identity,
not against weights); the `--daemon` row lines still render keys sorted and
floats at f64 width, so answer parity with the local lane is per field, not per
byte, for rows (the leading envelope and refusal lines are byte-identical).
Tests: `tests/integration/daemon.rs` (#59/#53 section),
`tests/integration/mcp_search_code.rs`, `tests/integration/semantic_tx_as_of.rs`.

### MCP `symbol_at` + `tx_as_of`

MCP `symbol_at` accepts `tx_as_of` (RFC 3339), closing the last daemon/MCP
transaction-time gap: it answers as the store knew the symbol at that
instant, through the daemon's `symbol_by_name` + `as_of.transaction_time` verb
(the `eg query symbol --tx-as-of --daemon` lane, history-inclusive, so
superseded versions count). `as_of` alongside it is the valid-time axis of the
bitemporal view; `commit` + `tx_as_of` is `unsupported_combination`, as on the
CLI. Malformed instants are `invalid_timestamp` with `field`, echo
control-sanitized and length-capped, before any daemon contact. The row adds
`transaction_time` (+ `repository_id`), the payload adds the resolver
`diagnostics`, an empty view is `no_match` carrying them, and a cross-repository
collision fails closed (`ambiguous_repository`). Tombstones do not hide a
symbol deleted after the instant. Audit at the time of the change: the daemon
takes `as_of.transaction_time` on exactly the verbs whose CLI lanes take
`--tx-as-of` (`symbol_by_name`, `semantic_search`); every other verb refuses it
with 501 `not_implemented`, and the other MCP tools have no CLI transaction-time
counterpart. Several distinct same-name symbols in ONE repository are
`ambiguous_symbol` (see below). Tests: `tests/integration/mcp_symbol_at.rs`.

### Same-name symbols in single-answer time views (ADR 0007 amendment)

`eg query symbol --at/--as-of` (local, embedded, `--daemon`) and MCP
`symbol_at` (`commit`, `as_of`, `tx_as_of`) no longer answer a name shared by
two or more distinct symbols in one repository with the first candidate. One
rule, `query::select_single_identity`, serves every transport: each identity
(stable record ID) collapses to its newest version at the commit / instant, the
identities whose newest version is newest overall are in view, one answers, and
two or more are `ambiguous_symbol` (CLI exit `1`, JSON envelope on stdout)
listing `candidates` with `record_id`, `repo_relative_path`, `span`,
`valid_time`, `file_span_handle` in path / start line / record ID order.
`--candidate` / `candidate` (record ID or `file:span` handle) picks one; a
handle naming none is `no_match` (CLI exit `2`). `--package` / `--role` /
`--repo` narrow candidates first. A symbol removed before the instant is not in
view and never causes ambiguity, but its record ID still selects its last
version (deleted code stays searchable). The daemon `symbol_at_commit` and
`symbol_by_name` + `as_of.valid_time` verbs now return one row per identity (not
per repository). The `--as-of` completeness stamp (#121) counts versions of the
answered symbol only. `--candidate` without `--at` / `--as-of`, or with
`--tx-as-of`, is `unsupported_combination`. Tests:
`tests/integration/ambiguous_time_views.rs`, `src/query/single_identity.rs`.

### Corrupt vs absent vector index (#489)

A CORRUPT vector index is no longer indistinguishable from an ABSENT one (issue
#489). `AletheiaDB` 0.2.0 loads per-property vector indexes in parallel WITH
ERROR ISOLATION — a corrupted or unreadable index is SKIPPED with a warning
instead of aborting the load — and a skipped index is simply missing from
`list_vector_indexes()`, so "never `--embed`ed" and "embedded, and the index is
damaged" reached the #104 gate looking identical and both answered
`semantic_index_absent` ("re-run ingest with --embed"). That is a data-loss
condition reported as a benign configuration one — the same dishonesty
`embedding_identity_unrecorded` exists to prevent. The fix is an ON-DISK PROBE:
when the engine reports no `embedding` index, Egregore checks the store's own
persisted index directory (derived from the SAME `durable_config_for_data_dir`
call the store is opened with; the nested and flattened `vector/<property>`
layouts are both probed, so an upstream layout change degrades to the old
"absent" answer rather than a wrong one). A surviving property directory is
PROVABLY the skip condition (upstream's loader requires `meta.idx`), so the
three-way `VectorIndexState` (`Loaded`/`Unreadable`/`Absent`) replaces the
`Option<usize>` dimension probe throughout. `eg query semantic` (and
`semantic-memory`/`semantic-context`) REFUSE an unreadable index with the stable
code `semantic_index_unreadable` at a NEW distinct exit code 11 — an ADDED case,
never a renumbering: 7/8/9/10 and the exit-2 `semantic_index_absent` outcome are
unchanged, and a genuinely never-embedded store still exits 2. The refusal
discloses `index_artifacts` (matched against a FIXED table of AletheiaDB index
filenames — `meta.idx`/`mappings.idx`/`current.usearch`/`current.usearch.mappings`
— so `&'static str` by construction and no operator-controlled filename can ride
into a diagnostic) plus the recorded `indexed_models` that built the lost index;
output stays allow-list only and byte-identical across runs. `eg inspect
--data-dir` reports the same state as `index_status` (`loaded`/`unreadable`/
`absent`), with `index_present: true` and `index_dimensions: null` for an
unreadable index (a skipped index reports no dimension; that null is NOT evidence
of absence), and the text view never says "absent" for it. The daemon
`semantic_search` verb gets a matching 422 `semantic_index_unreadable` distinct
from `missing_semantic_index`. The `--embed` WRITE path also refuses this store
BEFORE enabling anything: upstream documents that `enable_vector_index` over
skipped index files creates an EMPTY index whose next persistence cycle
OVERWRITES them, permanently losing the indexed vectors (only
`rebuild_vector_index` is a safe recovery, and Egregore never calls
`enable_vector_index` on a skipped index), so refusing leaves the damaged store
byte-identical and still repairable. HONEST LIMITS: the signal is on-disk
EVIDENCE, so a store whose index directory was deleted outright still reports
`absent`; upstream's skip warning is a plain stderr `eprintln!`, not an
installable observability seam, so the engine's own reason cannot be quoted; and
there is NO automatic repair — the remedy is a fresh `--data-dir`. See
`docs/cli/semantic-index-identity.md` and `docs/cli/store-upgrade.md`.

### `eg repair run --records` (#613)

Finds stored records that no longer decode and, under `--confirm`, takes them
out in one transaction under the store lease. List by default, from a private
copy. A tombstone with only its producer damaged is rewritten in place of
retired, so a deletion is never undone. Records of an unknown schema version and
entities that Egregore did not write are counted and never changed; a damaged
node with such an edge is kept (`keep_protected_edge`). Rows carry a
record ID only when it has the form of a known domain, and never a stored value.
Every decode error names the record's domain, its storage ID and this command.
HONEST LIMITS: a wrong string that still decodes is not found, and content comes
back only by ingesting the source again. The cause, a kill between the renames of
the string table and the graph file, is prevented by `AletheiaDB` since 0.5.0 (ADR 0018). See
`docs/cli/repair.md`.

## Runtime logs

### `eg scan-logs` (#319/#320/#321)

`eg scan-logs <log> --repo-path <repo>` extracts runtime log signatures from one
captured log file (issues #319/#320): a `LogSource`, one `ErrorSignature` per
`template-v1` fingerprint (a 1000×-repeated error collapses to one signature with
`occurrence_count` == the raw count), capped `LogEvent` exemplars, and hourly
`LogOccurrenceBucket` counts. Trust class `runtime_observation` — a program's own
claim, deterministically parsed but never verified. Records mint under the
`log:v3:` prefix (`LOG_SCHEMA_VERSION` == 3): every log record now carries a
retrievable `repository_id` field (issue #362, = the computed repository identity
a `--repo` selector resolves to), and each `LogOccurrenceBucket` also carries a
sorted `occurrence_timestamps` list (issue #364, RFC3339 UTC per-occurrence
instants preserved at full sub-second precision — fixed-width nanoseconds, so a
whole-second commit endpoint counts a `12:30:00.900` occurrence as after
`12:30:00`, not on the boundary; `len == occurrence_count`). Both are `#[serde(default)]` so legacy
`log:v2:` records still deserialize. Raw log text never enters the graph;
excerpts are `template-v1`-normalized, redacted, and bounded. A log outside
`--repo-path` is recorded as `<PATH>/<file name>`, never its host directory, so its
IDs do not depend on where it lives (issue #604). A Rust panic is one event with its
message and frames in both the old form and the one since Rust 1.73, which prints the
message below the header (issue #765). Deterministic
and byte-stable; CRLF and LF checkouts yield identical IDs. Unrecognized
(binary/non-UTF-8) input exits 1 with a machine-readable diagnostic and no partial
output. Add `--protected-raw-artifacts --protected-store <dir> --producer <id>`
(issue #321) to also capture the log's post-redaction bytes into the #60 protected
store as a `log_payload` blob (disabled by default; the graph never stores the
handle; capture I/O failure exits 3 with no partial manifest). See
`docs/cli/scan-logs.md` and `docs/schema/log-graph.md`.

### `eg resolve-frames` (#322)

`eg resolve-frames <log.graph.jsonl> --graph <code.graph.jsonl> --out <out>`
(issue #322) resolves the structured, redaction-safe backtrace frames captured
on each `ErrorSignature` (scan-time capture, since `template-v1` normalization
drops file paths and long backtraces) to code-graph targets, emitting
`FRAME_RESOLVES_TO` edges each labeled with a closed-set `frame_resolution`
(`resolved` / `ambiguous` / `path_only` / `unresolved`) plus a `frame_index`,
mirrored by an `EvidenceLink` on the signature. The ladder mirrors
`CallResolution` (#152/#134): `ambiguous` enumerates every candidate and never
silently picks one; `unresolved` targets a `Diagnostic` carrying the redacted
frame text, never an invented symbol; `path_only` targets the `File` node.
Frames into stdlib/deps are classified `external` in a per-signature tally and
mint no edge. A frame without `file:line` (a release build, #839) binds only to
the symbol with its whole path in the crate it names, so `app::store::load` never
binds to another `load`; a crate that no package here has is `unresolved`. `eg serve
--engine` uses the same rules. Accepts `--data-dir` and `--at`/`--as-of` (mutually exclusive).
The output ingests into the `scan-history` store it was resolved in (#766): the
edge has no commit, and the store links it to the newest version of the target.
Frames are non-identity. A binding proves the frame NAMES the symbol, never that
the symbol is at fault. Deterministic and byte-stable; raw log text never enters
the graph. See `docs/cli/resolve-frames.md`.

### `eg link-logs` (#323)

`eg link-logs --graph <graph.jsonl>... --out <out>` (issue #323) links each
`ErrorSignature` (#320) to the agent runs/commands that produced it, emitting
`EMITTED_DURING` evidence-link edges over a union graph of log + agent-memory +
verification + project records. Every edge carries exactly one closed-set
`basis`: `content_hash_join` (a `CommandRun`'s captured stdout/stderr
`OutputHandle.hash` equals the signature's `CAPTURED_FROM` `LogSource`
`source_artifact_hash` — exact byte equality, confidence `1.0`, inherently
within-repo) or `temporal_correlation` (the signature's `last_seen`/`first_seen`
falls inside an `AgentRun`/`AgentTurn` window `[started_at, finished_at]` ±
`--tolerance`, default 0, for the SAME repository — confidence `0.5`, "a
correlation lead, never causation"). Overlapping runs each mint one edge (no
silent winner); a signature with zero edges is tallied `uncorrelated`.
Repository boundary: `temporal_correlation` requires exactly one `Repository`
anchor and verifies each signature's `LogSource` recomputes to it (reading the
repository id the log ID hash already encoded — no new field); foreign or
anchor-ambiguous candidates are tallied `cross_repo_rejected`. Task/issue links
reuse `REFERENCES_TASK` (`ErrorSignature` → `Task`/`GitHubIssue`/`LocalTask`) —
no new project label. Every edge is mirrored by an `EvidenceLink` on the
signature (dual representation). Deterministic, byte-stable, idempotent; raw
log/transcript/command text never enters the graph; `--at`/`--as-of` mutually
exclusive (exit 1). See `docs/cli/link-logs.md` and the `EMITTED_DURING` basis
section of `docs/schema/log-graph.md`.

## Store inspection, scan coverage, export

### `eg inspect --data-dir` (#125)

`eg inspect --data-dir` inspects an embedded store directly — no daemon, no
network, no embeddings (issue #125, the daemon-free analog of #47). It reports
totals plus per-domain/per-kind/per-schema-version counts grouped by trust
class, counts unknown `(domain, kind, schema_version)` tuples distinctly, is
strictly read-only (the store is read via a throwaway temporary copy), and by
default emits one deterministic JSON line that is byte-identical across runs on
an unchanged store (`--format text` matches the JSONL inspect style). A missing
store, an empty directory, or an initialized store holding zero Egregore
records fails with a diagnostic naming the path — never successful zero
counts. See `docs/cli/inspect.md` for the JSON contract.

### A `--data-dir` that is not a store

Every `--data-dir` read refuses a path that is missing, empty, or a folder with
neither a `wal` nor an `indexes` folder, before the read copies or opens it:
exit 1, empty stdout, and one stderr line with the cause and the remedy. When
the folder has a store in its `.egregore` (the repository root was passed), the
line names that path. The engine opens any folder as a store without records,
so such a path used to answer `no_match` or an empty success. One of the two
folders is enough to pass: a damaged store is for the engine to report. Writes
that need an existing store (`forget`, `forget-repo`, `re-embed`, `decide`,
`retire`) make the same check, so they no longer create a store in a wrong
folder. See `docs/cli/query.md`.

### Scan coverage (#135, #403, #406)

`eg scan` makes file-level indexing coverage a stated, deterministic, queryable
fact (issue #135): one `ScanCoverage` node rides in the JSONL (attached to its
`Repository` by a `CONTAINS` edge, so it is citable, non-orphan, and validates
under `eg validate`) carrying `files_walked`, `files_indexed`,
`skipped_by_extension` (a sorted per-lowercased-extension tally, `""` for
no-extension), the named indexed-language scope, and `coverage_complete`.
`files_indexed` counts every walked file that received a graph `File` node — from
source-symbol extraction OR from a non-source File producer such as
manifest/dependency extraction (#180), so a tracked `Cargo.toml` that declares
dependencies is counted INDEXED (it gets a `File` node + queryable
`DependencyDeclaration` facts), never mislabeled under `skipped_by_extension`;
the tally is finalized (`reconcile_scan_coverage`) after all File-producing
extractors run, so any future non-source File producer is covered too. A
`Cargo.toml` with no dependencies mints no `File` node and stays honestly
skipped under `toml`. `indexed_languages` names the parsed SOURCE-language scope
specifically (manifests are not a "language" and add no entry). On a Git working
tree `eg scan` also prints a human-readable summary to stderr
(`scan coverage: N files walked, M indexed, K skipped` + skipped-by-extension +
`indexed languages: Rust, Python, TypeScript, Go`). The named scope is the REAL
4-language extractor capability (Rust/Python/TypeScript/Go), derived from
`languages::Language::ALL` — the issue's "Rust only" text was stale. Excluded
directories (`.git`, `target`, nested Git worktrees) are never walked, so they
never dilute the counts (AC7); when `coverage_complete` is true,
`files_indexed + sum(skipped_by_extension) == files_walked` (AC4). The non-Git
filesystem-walk fallback has no walked/skipped denominator, so it reports
best-effort counts with `coverage_complete: false` and suppresses the stderr
summary rather than fabricate one. `eg inspect` surfaces the same coverage block
over both `--graph` and `--data-dir`, so an agent can tell "0 results because
absent" from "0 results because that file was never indexed". Over `--graph`,
equal-ID `ScanCoverage` versions in an exported JSONL are collapsed to the
freshest by `valid_time` instant, then — on a same-UTC-second tie — by the
record's full-precision `coverage_generation` instant (a nanosecond RFC 3339
timestamp captured at scan time; non-identity, additive, never affects record
IDs or any other node's `valid_time`), so the newer of two same-second scans
wins deterministically regardless of physical line order (issue #406). The
residual tie — two scans within the same NANOSECOND, or a legacy record produced
before `coverage_generation` existed — falls through to a content tiebreak; use
`--data-dir` (authoritative, ordered by store write-order) for those and other
sub-second re-scan scenarios. The
`codegraph` `SCHEMA_VERSION` is 6 (bumped 5→6 for the `ScanCoverage` node). `eg
refresh` (the incremental path) maintains this same node (issue #403): each
refresh recomputes coverage against the current tree — running manifest
dependency extraction first, exactly like a full scan, so a dependency-declaring
`Cargo.toml` stays `files_indexed` and is never misclassified as skipped `toml`
— and re-emits the repo-keyed `ScanCoverage`, superseding the prior version in
the store, so `eg inspect --data-dir` never reports stale
`files_walked`/`files_indexed` after files are added or removed. See
`docs/cli/scan.md` and `docs/cli/inspect.md`.

### Bounded-memory history: streamed replay and chunked ingest (#519)

`scan-history` re-extracts the whole tree at every commit. Neither producing nor
ingesting its output loads it whole any more: replay streams commit by commit through
a disk-backed external sort (`docs/cli/scan-history.md`), and an embedded ingest without `--embed`
(including `eg init`'s history batch) streams the file in 20,000-record chunks with the
same writes and summary as a whole-batch ingest (`docs/cli/ingest.md`). Graphs out of
canonical ID order, or carrying checked evidence citations, keep the whole-batch path.
The daemon adapter streams an eligible graph too, as requests of at most 20,000 records
and about 8 MiB, each with key `<key>:batch:<n>`, the `Repository` nodes first; records
of one ID share a batch, a code-graph request that repeats a recovery key goes as parts `<key>:part:<n>` in which each key appears once (`docs/cli/ingest.md`), a graph with a tombstone goes whole, and `eg serve`'s code feed diffs its outputs from disk by line digest, so a feed
step holds neither the history text nor a request over the daemon's 32 MiB limit (#513).
`eg init` gains the `scan-history` window flags (`--max-commits`, `--since`,
`--from`/`--to`), refused before anything is written when invalid; with none given it
still replays full history (`docs/cli/init.md`).

### Per-commit history deltas (ADR 0009)

`scan-history` writes only what changed at each commit: a record equal (temporal
provenance and producer aside) to the same ID's record at the previously replayed
commit is left out, and the commit's `Commit` node carries a `history_delta` marker
(`base_commit`, sorted `retired` IDs). The JSONL file and the embedded store hold only
the deltas, so they grow with what changes rather than commits × tree size.

Contract for readers: every `--graph` read (`load_records_from_jsonl`) and every
embedded read (`read_all_records` and the reads built on it) rebuilds each commit's
full state (`history_delta::materialize`), with each carried record stamped with the
commit it is carried to. Every lane therefore answers exactly as over a full-copy
replay: `--at`/`--as-of`, HEAD-anchored corpora, `lifeline`, deleted-symbol rows,
`deltas`. Pinned by `tests/integration/history_streaming.rs` (rebuilt streamed output
is byte-identical to the in-memory full-copy replay for every window form) and
`tests/integration/history_deltas.rs` (`--graph` and `--data-dir` answers agree at
every commit; resume continues the chain). The rebuild is idempotent, so legacy
full-copy graphs read unchanged. Only replay-owned code facts are carried: a record
another producer stamped with a chain commit (a captured `BenchmarkRun`, a
commit-pinned evidence edge) stays at its own commit, so `query bench --at` and
evidence routing keep their per-commit meaning. A repository whose replay of a shared
SHA has no marker (a legacy full-copy history beside a delta one) keeps its records as
stored. `query similar` resolves a carried copy to the stored vector of the version
live at its commit. `eg export` dumps the stored deltas. Ingest resolves
an edge whose endpoint did not change at the edge's commit to the endpoint's version
live at that commit. `SCHEMA_VERSION` is 12 so older readers refuse delta graphs.
Honest limits: the rebuilt view is held in memory by readers (interval-based lanes
are the follow-up); see `docs/cli/scan-history.md` for the shared-SHA multi-repo
routing limit.

### Code history as versions (ADR 0025)

`eg ingest --history-versions` and `eg init --history-versions` store a `scan-history`
replay as AletheiaDB versions: one node or edge per record and line of first parents,
one version per change, valid from the commit. A line that rests on another commit is a
namespace and stores only what differs. Deleted is a version with `deleted: true`.

Contract: `read_all_records_physical` gives the records of the ingested delta stream, so
every reader answers as over a store of copies. Pinned by
`src/adapters/aletheiadb/versions/tests.rs` (branched and random repositories, growth,
cut-off ingests, past views) and `tests/integration/history_versions.rs` (lanes, `init`,
`refresh`, `export`, `repair`). The placement model is specified and tested against a
whole-state model in `src/history_lines.rs`. A store has one layout for good; what the
layout does not take is refused with `history_versions_refused` (exit 1), never stored in
part as copies. A query lane reads only the versions that its view shows
(`versions/planned.rs`), and the daemon tools walk to the records they need (ADR 0026):
the answers are those of a whole read, pinned by `versions/tests.rs` and
`neighborhood/tests.rs`. Honest limits: a store with a cut-off commit is read whole;
`eg re-embed` sees only the current tree's records; the daemon
adds no commits; no conversion of an existing store yet.

### First-parent history replay (#651)

`scan-history --first-parent` replays only the first-parent chain of `HEAD`, so each
commit's delta base is its first parent and a merge records only its diff against its
first parent. The default topo-order walk encodes each commit against the commit
replayed before it, which on a history of late merges from branches of an old trunk is
often not a parent: on `littleguy` a 10-commit topo window wrote 600k records and one
merge 213k. Side-branch commits are not replayed and get no `PARENT_OF` edge; a window
counts trunk commits. The tip and window node carry an optional `first_parent: true`
(additive, no `SCHEMA_VERSION` bump: a default replay writes no such key and keeps its
bytes), a first-parent window node has its own ID, and `--resume-from` refuses a
frontier of the other walk with `history_walk_mismatch` (exit 2, nothing written). The
`eg serve` code feed always replays this way and counts first-parent commits; a topo
frontier left by an older `eg serve` falls back to one full first-parent replay, as does
any failed resume, a limit included. The head
commit's tree facts are the same under both walks. Pinned by
`tests/integration/history_first_parent.rs` and `tests/integration/serve_feed.rs`.
`--resume-from` streams its frontier (`history::write_resumed_history_jsonl`): three reads
keep a `ChainStub` per record, the tip state's fingerprints and one new commit at a time,
and an external sort writes the bytes of a fresh replay. On `littleguy` it resumed 3 trunk
commits from a 1.29 GB frontier at 2,753 MiB in 147 s, byte-identical to a fresh replay;
the in-memory resume passed 6,986 MiB before it finished parsing. A frontier of several
repositories, one whose chains share a commit SHA, or one written with `--raw-literals`
that the run redacts resumes in memory (`StreamedResume::InMemory`). Pinned by
`tests/integration/history_streamed_resume.rs` and the stub-state tests in
`src/history_delta/tests.rs`. The history catch-up of `eg refresh` streams its frontier the
same way, with the same three in-memory cases, which it names on stderr. A cold-cache
refresh (the first after `eg init`) finds the records to retire in the store as stored,
without rebuilding every commit: 13,569 MiB to 3,387 MiB on a 60-commit slice of this
repository.

### `eg ingest --adapter daemon` sends every record domain (#559)

The daemon refuses a request whose records do not all carry the ID prefix of the
domain it names, and the CLI used to send every record as `codegraph`, so no
agent-memory, log, verification, artifact, project, semantic, or user-context record
could reach a daemon-served store from `eg ingest` (the documented remedy for
`store_contended`). The client now splits the graph by record-ID prefix and sends one
request per domain, code graph first, then agent sessions (a `PatchArtifact` names
its producer session), and the rest of agent memory after the domains it cites. A
single-domain graph keeps the caller's key; a mixed one keys each request
`<key>:<group>` (the group is the domain name, or `agent_sessions`); only a
code-graph-only graph streams in batches, so a mixed graph goes whole, per domain. An
unknown prefix is
refused before anything is sent; a refused record stops the domains after it, each
reported as `not sent`. Every record is sent. The project, evidence, and user-context edges the
daemon makes itself, which importer output and `eg export` dumps carry, are restatements when they
match the daemon's edge on every field but `summary` and `producer`: the daemon writes the submitted edge
and drops its own copy (#578). A record that reuses such an ID for anything else refuses the request. The
`eg serve` feed sends those edges too, so a criterion's `EXTERNAL_HANDLE` is no longer lost. A mixed graph is no longer one atomic request: the
domains before a refusal stay written, and a same-key retry replays them. See
`docs/cli/ingest.md`.

### `eg export` JSONL dump

`eg export --data-dir <dir> --out <file.jsonl>` dumps every persisted record of
an embedded store back to canonical JSONL — the inverse of `eg ingest`, distinct
from the #68 evidence bundle (no header, manifest, run id, or timestamp). It
reads the same physical inventory `eg inspect --data-dir` uses
(`inspect_all_records` through the throwaway read-only copy → strictly
read-only) and emits nodes, edges, valid-time tombstones, diagnostics,
superseded versions, and unknown-version records across all domains in the exact
shapes `scan`/`ingest` emit, so re-ingesting the export into a fresh `--data-dir`
reproduces the `eg inspect` totals and per-domain/kind/schema-version counts
(parity holds for stores ingested once, without retractions). Order (#713):
edges, nodes, tombstones, each by record ID, and the versions of one ID in write
order, so the last one is current for `--graph` reads and for a re-ingest; a
tombstone that a later write superseded and an edge version that a later one
repeats are left out; in a store with history the working-tree versions of an ID
stand after its commit versions when newer, else before them, and ingest writes
them after (or before) every commit version of the batch. Repeated exports of an
unchanged store are byte-identical. The privacy deviation from "every physical
record": a record hidden by `eg forget` (#231) OR `eg forget-repo` eviction (#248) is never
re-emitted (every physical version of the suppressed id is dropped, fail-closed
on privacy, AND any surviving edge whose source/target endpoint is a suppressed
id is dropped — the JSONL analog of the serving read's liveness, so no live edge
strands on a vanished node), while its `Retraction`/eviction event and tombstone
audit trail are preserved — so a re-ingested export of a store containing
retractions and/or evictions is `eg validate`-clean. Unknown `(domain, kind, schema_version)` records (only
bumped versions of known kinds, since ingest rejects unknown kinds at the write
path) re-emit their reconstructed canonical line verbatim; a record that cannot
be reconstructed (a required prop absent — only reachable via artificial raw
injection) is surfaced as an enumerated stderr skip diagnostic, the single
documented lossless exception. Redacted records carry as-is (protected raw
payloads stay `protected:v1:` handles/hashes, never rehydrated). A missing,
empty, unreadable, or record-empty `--data-dir` fails with a diagnostic naming
the path and writes no output file. See `docs/cli/export.md`.

### `eg export scip` (#233)

`eg export scip --graph <f>|--data-dir <d> --out <index.scip>` emits a
DEFINITIONS-ONLY SCIP code-intelligence index (issue #233) — the one-way interop
bridge that lights up go-to-definition and workspace-symbol search in
SCIP/LSIF consumers (Sourcegraph, editor indexes), but NOT find-references: graph
edges are positionless, so the index carries zero reference occurrences (follow-ups
#462 reference-occurrence spans, #463 column-precise ranges). Built on
Sourcegraph's official pure-Rust `scip` crate (no `protoc`/C). Each `File` node →
one `Document`; each span-bearing `Symbol`/`Module` node → one `SymbolInformation`
+ one `SymbolRole::Definition` `Occurrence` with a whole-line
`[start_line-1, 0, end_line, 0]` range (no source re-read). Visibility/signature/doc
ride `documentation`/`signature_documentation`. Monikers are GLOBAL
(`scip-egregore cargo <repo-name> 0.0.0 <descriptors>`), grammar-valid via the
crate's own `Symbol` formatter, with descriptors derived deterministically from
ADR-0004 identity (module-qualified name split on `::`, kind-driven suffix, the
source-order disambiguator feeding the SCIP method slot). Fabrication guards
(AC#7): positionless edges, `Diagnostic` stubs, span-less nodes, and anonymous
`impl` blocks are DROPPED and tallied in the stdout report. Strictly read-only,
fully local (no network/upload), byte-identical across runs and independent of
insertion order (documents sorted by path; entries by
`(start_line, name, record_id)`). The bare `eg export` JSONL dump is unchanged.
See `docs/cli/export-scip.md`.

## Extraction facts

### A repository's Git config never runs a program (Warden)

`eg scan`, `scan-history`, `refresh`, `init`, `brief`, `freshness` and every
other command that runs Git inside an operator's repository spawn it through
`crate::git_command::git()`, which pins `-c core.fsmonitor=false` ahead of the
subcommand. Command-line configuration outranks every config file, so a
checkout whose `.git/config` (attacker-chosen when the repository arrives as an
archive with its `.git` directory) names a `core.fsmonitor` hook cannot make an
index-reading command (`ls-files`, `check-ignore`, `diff`, `status`) execute it.
The same constructor pins `-c log.showSignature=false`, so a signed commit
never runs the configured `gpg.program` (`git log` and `git show` would run it
in `scan-history`, `init`, `refresh` and `doctor`). It also keeps Git off the
network (`GIT_NO_LAZY_FETCH=1`, and an empty `GIT_ALLOW_PROTOCOL` for a Git
that does not know the first): a repository that calls itself a partial clone
(`extensions.partialClone`) would otherwise make Git fetch a missing object
from the remote in `.git/config`, with its `core.sshCommand`. A missing object
is an error, so `scan-history` over a real partial clone (`git clone
--filter=...`) needs the objects fetched first
(`docs/cli/scan-history.md`). Only the served code feed fetches, through
`network_git()`, from the remote its caller names.
Patch-rendering `git diff` calls also pass `--no-ext-diff` and `--no-textconv`,
so `diff.external` and `diff.<driver>.textconv` programs never run and `eg
brief` hunk ranges count the file's real lines. A unit test in
`src/git_command.rs` fails if production code spawns `Command::new("git")`
directly; `tests/integration/git_config_command_exec.rs` drives `eg scan`,
`scan-history`, `doctor`, `brief` and `risk` over hostile fixtures.

Honest limit: a `filter.<driver>.clean` program that a tracked
`.gitattributes` assigns and `.git/config` defines can still run when `eg brief`,
`eg risk` without `--range`, or `eg freshness` makes Git hash a modified working-tree file, because Git
offers no switch that disables clean filters by key. Do not run those
commands on a working tree whose `.git/config` you have not read.

### A repository's symlinks never make a read leave it (Warden)

A committed symlink is an ordinary `git clone` result, so `eg scan`, `refresh`,
`init`, `import docs` and `brief` never read a file that resolves outside the
repository root. Discovery skips a tracked path whose directory resolves
outside the root (a shipped checkout's `vendor -> /elsewhere`); the manifest
reader refuses a `Cargo.lock` or `Cargo.toml` it opens by name when it resolves
outside (the lockfile reads as `lockfile_unreadable`, the manifest as
unverifiable); `import docs` treats an outside doc root as absent; and `brief`
counts zero lines for an untracked path that resolves outside or is not a
regular file (`/dev/zero` used to grow one line buffer until the allocation
aborted). The shared check is `crate::fs::resolves_within_repo` /
`read_repo_file`; symlinks that stay inside the repository are followed as
before. `tests/integration/scan_symlink_escape.rs` drives each case through the
binary. See `docs/cli/scan.md`, "Nothing outside the repository is read".

Honest limit: the check resolves a path, then reads it. A local process that
swaps a directory for a symlink between the two can still race it; the threat
model here is repository content, not a concurrent local attacker.

### A planted symlink never makes a write leave the directory (Warden)

A clone can hold a symlink at a name `eg` writes by itself. The sidecar index
(`<graph>.idx`), the refresh cache (`codegraph-cache.json`), the GitHub import
state, the encrypted store's marker and `encryption.state`, and the `eg repair`
reports are written by `crate::fs::replace_file`: a staging file with a random
name, then a rename that replaces a symlink and never follows it. `eg refresh`
counts a symlink at the cache path as no cache, so it never reads the target
and rebuilds every file. `tests/integration/planted_write_symlink.rs` drives
the scan and refresh cases through the binary.

Honest limits: a path the operator types (`--out graph.jsonl`) is still
followed when it is a symlink, as a shell redirect would (`--out /dev/stdout`
needs it), and so is a data directory that is itself a symlink. Do not reuse a
data directory that came with a repository: its records are whatever the author
put there.

### Receiver method calls with an unproven type are `ambiguous` (#589)

A `CALLS` edge is labeled `resolved` (confidence `1.0`, with call-site spans)
only when exactly one in-repo definition matches AND the call site pins its
callee to in-repo code: a bare or path call, a `self.method()` call narrowed to
its owner, or a method call whose receiver is provably trait-typed (#267),
provably a unique local type (#441), or typed as a unique local trait whose own
method is the match (`d: &crate::Device` calling `Device::read`). A method call on any other receiver
(`s.as_bytes()` where `s: String`) may reach a method of a type outside the
graph, so a single in-repo name match is labeled `ambiguous`: no asserted
confidence, no `call_site_spans`. Measured against rust-analyzer on regex, http
and bytes, `resolved` was 87–96% precise and 97% of its false positives were
this shape. The change is extractor precision, not a record-shape change, so
`SCHEMA_VERSION` is unchanged; a re-scan re-labels every edge. Tests:
`tests/integration/open_receiver_calls.rs` and the `open_receiver_*` unit tests
in `src/languages/cross_file.rs`.

### A `resolved` call names its callee's owner (#667, #656)

A shared name is not a shared identity. The extractor records what the path that
names a callee, or types its receiver, refers to where it is written (the module's own items, its
imports, the enclosing blocks' imports), and the resolver compares that with the
type whose `impl` block holds the candidate:

- **Same-named types.** `Config::default()`, `self.m()` and `x.m()` on an `x:
  Config` never bind a method of another module's `Config`. When the named type has no such method in the graph
  (a `#[derive(Default)]`), the call is `unresolved`.
- **Trait-impl methods.** `impl Trait for T` is a certain callee only when `T` is
  a proven local type and the receiver reaches it without a dereference.
  Otherwise the edge is `ambiguous`: on an external type (`impl Sealed for
  String`) or an alias, the type's own method wins; behind a reference, an
  `impl Trait for &mut T` is found first.
- **Local bindings.** A bare call of a parameter, `let`, closure parameter or
  pattern binding is `unresolved`, because its callee is a value and never a
  graph symbol. The same holds inside a macro's arguments
  (`assert_eq!(walk(), 2)`). Rust's lexical scopes apply, so a call
  before or outside the binding keeps its edge.
- **Imports.** An import names the callee of a bare call: `use a::f as g; g()`
  binds `a::f`, also through a re-export (`pub use a::f as g`), a `std` import binds nothing in the graph, and a path into a
  crate that the repository does not hold is at most `ambiguous`.
- **Star re-exports.** When the imported module does not hold the name itself,
  its `pub use m::*` items are followed, through any number of globs, to the
  module that does (issue #719); a glob of an imported module (`use m as n;
  pub use n::*`) opens the module it names. A private or
  restricted (`pub(super)`, `pub(in path)`, `pub(crate)`) import, glob or
  function does not pass through a glob outside the module it is visible in
  (issue #728). When no followed module holds the name (an outside
  crate, a macro), a same-named function elsewhere is at most `ambiguous`.

Measured against rust-analyzer 1.95.0 (2026-12-22; an edge counts when
rust-analyzer judged its call site; before = trunk `481faa9`):

| Repository | `resolved` correct / judged, before | after | true calls with any edge |
| --- | --- | --- | --- |
| regex `fde4946` | 2709 / 2731 | 3065 / 3065 | 81.3%, unchanged |
| http `e8e7ef1` | 365 / 368 | 388 / 388 | 71.8%, unchanged |
| bytes `67edc2b` | 284 / 286 | 285 / 285 | 64.9%, unchanged |
| clap `275db34e` | 1289 / 1291 | 1296 / 1297 | 69.4%, unchanged |
| ripgrep `3e85c6c` | 1456 / 1463 | 1458 / 1458 | 76.3%, unchanged |
| serde_json `fb0e084` | 389 / 392 | 384 / 386 | 66.9%, unchanged |
| semver `9e60e4c` | 131 / 131 | 131 / 131 | 87.8%, unchanged |
| aho-corasick `6c0abf5` | 299 / 302 | 312 / 315 | 80.0%, unchanged |

The first four are the issue's repositories; the fix was developed against
their errors, and the errors in the other four drove two later rules, so none of
the eight is an unseen sample. Of the 6 edges still judged wrong, 3 (clap,
serde_json) sit in `#[cfg]` branches that rust-analyzer did not analyze, and 3
(aho-corasick) are calls through a generic bound with one in-crate implementor,
which #267 labels `resolved` by design.

Honest limits: a type that only a glob import brings into scope is identified by
its name when that name is unique in the crate, else not at all; an unknown crate
name in `tests/`, `examples/`, `benches/` or `src/bin/` is read as the package's
own library, because the facts do not hold package names; macro-expanded bindings
are invisible; and an edition 2015 glob path that
starts at the crate root is not followed. No record shape changed, so `SCHEMA_VERSION` is unchanged; the cached call
facts did, so `CACHE_SCHEMA_VERSION` went to 38, to 40 for #719, and to 46 for #728. A re-scan re-labels every edge.
Tests: `tests/integration/call_callee_identity.rs`.

### Calls inside macro arguments are call sites (#709)

Tree-sitter leaves a macro's arguments as a token tree, so a call there used to
reach the graph only through the same-file textual pass: no `resolution`, no
callee in another file, and no edge at all when the same body also called a local
binding of that name (`assert!(self.walk()); let walk = || false; walk();`).

The extractor now reads each call from the tokens and records the same call fact as
for a call outside a macro: `name(…)`, `path::name(…)`, `self.name(…)`,
`receiver.name(…)`, each with an optional turbofish, at any nesting. The resolver
therefore labels these edges `resolved`, `ambiguous` or `unresolved` by the rules
above, across files, and a `resolved` edge cites the call's own span. Names that
the macro's tokens bind (closure parameters, `let`, `if let`, `for`, match arms,
`select!` branches, `matches!` guards, a declared `fn`) are local bindings in their
own scope, so a call of one is `unresolved`. Attributes, macro names, constructors
and mentions without an argument list are not calls.
The body of an item that the macro's tokens declare, a nested `macro_rules!` included,
is skipped: its calls are not the enclosing function's. A comma inside a closure's
`|…|`, and the one before the `if` of a `select!` precondition, ends no scope, so the
names bound around it stay bound (#730; `CACHE_SCHEMA_VERSION` 45).

Measured on eight crates from crates.io (2026-12-23; before = trunk `86fd0ac`),
over calls whose caller and callee rust-analyzer 1.95.0 judged:

| Crate | `resolved` edges, before → after | confirmed by rust-analyzer | true calls with any edge |
| --- | --- | --- | --- |
| regex-automata 0.4.19 | 1723 → 1839 | 1723 → 1825 | 3838 → 3913 of 4524 |
| clap_builder 4.6.0 | 828 → 958 | 820 → 863 | 1613 → 1641 of 1817 |
| h2 0.4.21 | 535 → 599 | 535 → 599 | 1585 → 1649 of 1780 |
| indexmap 2.14.0 | 565 → 621 | 565 → 621 | 1033 → 1183 of 1240 |
| http 1.4.0 | 347 → 385 | 347 → 385 | 580 → 626 of 793 |
| aho-corasick 1.1.4 | 312 → 337 | 298 → 298 | 581 of 730, unchanged |
| bytes 1.11.1 | 237 → 246 | 231 → 231 | 433 of 600, unchanged |
| hyper 1.13.1 | 25 → 26 | 25 → 26 | 44 of 63, unchanged |

The new `resolved` edges without confirmation are calls for which rust-analyzer's
index holds no reference to that function on that line, right or wrong. Each was read
by hand and none was wrong. No edge that was `resolved` before changed.

Honest limits: a macro is not expanded, so calls in its body are invisible, and
tokens that only look like a call (`name (…)` in a macro's own syntax) are read as
one; a `use` or a typed `let` inside a macro's arguments is not read. A method call
on a receiver of unproven type links every same-named method here too, so a
repository whose tests assert on common method names gets more `ambiguous` edges:
Egregore's own graph grew from 724k to 861k records, almost all of them. No record
shape changed, so `SCHEMA_VERSION` is unchanged; the cached call facts did, so
`CACHE_SCHEMA_VERSION` went to 42. Tests: `tests/integration/call_callee_identity.rs`.

### A bare call means the caller's own module (#716)

`now()` in module `a` is `a::now` when `a` defines that function, whatever other
modules define. The extractor records the function's ID on the call
(`own_functions`), the edge is `resolved`, and no other definition gets an edge.
The name stays with the rules above when something nearer or a `cfg` can bind it:
a local binding, an item or import of an enclosing block (also around a nested
function), a glob import in a block, or a module-level import of the same name.
A module-level glob import does not compete, because a module's own item shadows
it. `#[cfg]` alternatives of the function are `ambiguous` among themselves.

When one file defines the name in several places, the edge goes to the caller's
own function, not to the last definition in the file.

Measured against rust-analyzer 1.95.0 on ripgrep, serde_json, regex and clap
(2026-12-24; before = trunk `e182526`, with #709): `resolved` edges between judged
functions went from 7294 to 7952, and rust-analyzer confirms all 658 new ones. The
14 it does not confirm are the same before and after. No true call lost its edge.
On this repository `ambiguous` edges fell from 677,792 to 369,338, records from
874,942 to 579,737 and the graph file from 710 MB to 494 MB.

Honest limits: a function that a macro generates is not in the graph, so its
callers keep the old fan-out. A function under a `#[cfg]` in a module with a glob
import follows the rules of #867 below. No record shape changed, so
`SCHEMA_VERSION` is unchanged; `CACHE_SCHEMA_VERSION` went 42 → 43.
Tests: `tests/integration/call_callee_identity.rs`.

### A declared name is no call (#738)

The same-file textual pass reads the text of a function to find the calls that
have no call fact. That text no longer holds the names that it declares: the
function's own, and those of items nested in it (functions, methods, types). So
`fn go(` in `A::go` is no call of `B::go`, a Python decorator that returns its inner
function `REFERENCES` it and does not call it, and `interface{ Close() error }` in a
Go signature calls no `Close`. A computed TypeScript method name `[KEY]` still
references `KEY`.

Measured on 2026-12-28 with `eg scan` before and after:

| Repository | `CALLS` edges before | removed | of them now `REFERENCES` |
| --- | ---: | ---: | ---: |
| ripgrep 15.1.0 | 24,933 | 901 | 56 |
| flask 3.1.0 | 1,319 | 870 | 165 |
| zod v4.1.0 | 548 | 64 | 5 |
| cobra v1.10.1 | 606 | 0 | 0 |

A text search of the caller found no call of the name for any removed edge. No
edge with a `resolution` changed.

Honest limits: names that a function binds with `let`, a parameter or `const go = …`
still match a same-named definition, and so does an `fn go(` inside a macro's
arguments. A real call is still matched by name alone here, so it can link the
file's last definition of that name. No record shape changed, so `SCHEMA_VERSION`
is unchanged; `CACHE_SCHEMA_VERSION` went 50 → 51. Tests:
`tests/integration/declared_names.rs`.

### A path or a type picks the callee within one file (#739)

The per-file text pass links a name to the file's last definition of it. When a
call names an earlier one, that pass now stays silent and the repo-wide pass
makes the edge, same-file target included:

- `super::f()`, `crate::f()`, `self::a::f()`, `a::f()` and a call through an
  imported module mean the function at that path. The extractor records its ID on
  the call (`own_functions`, as for #716), and the edge is `resolved`.
- `Self::go()`, `self.go()`, `A::go()` and `a.go()` with `a: &A` mean the method
  of `A`, under the rules for the callee's owner above (#667).

Before, such a call had an edge to the wrong definition or, in a function that has
the callee's own name, no edge at all.

A path call keeps the older rules when a module-level import binds a segment of
the path (a `cfg` alternative), when a glob import in an enclosing block can bind
its first segment, and for `crate::` in a file whose module path is unknown
(`tests/common/mod.rs`). `#[cfg]` alternatives are `ambiguous` among themselves.

Measured on aho-corasick, bstr, clap_builder, regex-automata, serde_json, syn and
tokio (2026-12-28): 843 edges to the last definition are gone, and 783 `resolved`
and 582 `ambiguous` edges to the named owner's own definitions are new. For 11 of
the 843 no other edge replaces it; the callee is outside the graph or behind an
import alias. On this repository 199 `resolved` edges are new.

Honest limits: `super::f()` in an out-of-line `tests.rs` reaches another file, so
it stays `ambiguous` among all functions named `f`. A receiver of unproven type
has the rule of #853 below. No record shape changed, so `SCHEMA_VERSION` is unchanged; `CACHE_SCHEMA_VERSION` went
51 → 52.
Tests: `tests/integration/call_callee_identity.rs`.

### A glob import brings a function of the same file into scope (#847)

`use super::*;` in `mod tests` puts the parent's functions in scope. A bare `load()`
there has no function of its own module to mean, so the per-file text pass linked it
to the file's last definition named `load`, a method included. Now:

- The extractor follows the module-level globs of the caller's module within the file:
  `super::*`, `self::a::*`, `crate::a::*`, a child module's `a::*`, and the globs of
  the modules that they open. The function that they bring in is recorded on the call
  (`own_functions`, as for #716), and the edge is `resolved`. A glob of another crate
  next to it changes nothing, because two globs with one name do not compile.
- When the file does not decide the callee, every function of that name is a
  candidate, as the `resolution` contract says. Before, only the file's last one was.
- A bare call never has an edge to a method or a trait method. `drop(x)` is no call of
  a `Drop::drop` in the file.

A private function passes only the globs inside the module that can see it (#728). The
older `ambiguous` answer stays when there are several globs and one on the way, a
module that it opens, or the function itself is under a `cfg`. It also stays when a module on the way imports the
name or has an `extern` item of it, and when the glob is in a block.

Two items hide a glob in a special way (#867):

- A function under a `#[cfg]` hides the globs of its module only while the `cfg` is
  on. What they bring in is a candidate too, and both edges are `ambiguous`. When such
  a glob opens another file or crate, every function of the name is a candidate. The
  function stays the only callee when the caller is under the same `cfg`, or when a
  second one of its name has the opposite `cfg` (`unix` and `not(unix)`). The same holds
  for a function of the caller's own module. Two modules of one name are `cfg`
  alternatives, so an item of one does not hide the globs of the other.
- A `const`, a `static` and the constructor of a tuple or unit struct are the callee
  themselves. The call has an edge to that item and none to a function of the name.

Measured with `eg scan` before and after (2026-12-30), `CALLS` edges:

| Repository | before | wrong candidates gone | `drop(x)` to a method gone | newly `resolved` |
| --- | ---: | ---: | ---: | ---: |
| this repository | 569,560 | 1,475 | 85 | 253 |
| aletheiadb 0.6.0 | 589,563 | 1,378 | 35 | 177 |
| tokio 1.53.4 | 101,501 | 38 | 223 | 6 |
| hyper 1.13.1 | 4,651 | 6 | 11 | 3 |

aho-corasick, bstr, jsonschema, rayon-core, serde_json, syn and url did not change. In
tokio, one test lost its seven candidates and has no `CALLS` edge now: it calls
`channel::<i32>(16)`, and the text pass reads a call with type arguments as a
`REFERENCES` edge, as it does for a function of the caller's own module.

Honest limits: `use super::*` in an out-of-line `tests.rs` opens another file, so its
calls stay `ambiguous`. A function that a macro generates is not in the graph. A
`const` or a struct under a `cfg` leaves the callee open, so a single function of the
name in the repository can still be `resolved`. No record shape changed, so
`SCHEMA_VERSION` is unchanged; `CACHE_SCHEMA_VERSION` went 52 → 53. Tests: `tests/integration/call_callee_identity.rs`.

### A receiver of unknown type means every method of the name, in its own file too (#853)

`make().go()` can call each method `go`, and the `resolution` contract gives each one
an `ambiguous` edge. In the caller's own file only the last definition named `go` got
one, so `transitive-callers A::go` could answer `total=0` for a method that is called.
Now the repo-wide pass owns such a call when the file has several methods of the name,
or when its last definition of the name is no method:

- Each method of the name gets its edge, wherever the caller is.
- `x.go()` and `self.go()` never have an edge to a free function `go`. The text pass
  made one when the function was the file's last `go`.
- A receiver of known type still means that type's method only (#441, #739).

There is no limit on the candidates. #748 decided that no edge is dropped, and code in
two files always had all of them, so one file now costs what two files cost. Measured
with `eg scan` before and after (2026-12-30), release build:

| Repository | records before | after | new `ambiguous` edges | wrong edges gone | peak memory |
| --- | ---: | ---: | ---: | ---: | ---: |
| this repository | 756,938 | 758,466 | 1,658 | 130 | 2,086 → 2,085 MB |
| tokio 1.53.4 | 144,895 | 145,294 | 505 | 106 | 414 → 417 MB |
| regex-automata 0.4.19 | 41,856 | 42,640 | 804 | 20 | 155 → 157 MB |
| hashbrown 0.17.1 | 20,828 | 22,879 | 2,066 | 15 | 107 → 112 MB |
| clap_builder 4.6.0 | 14,601 | 15,017 | 418 | 2 | 85 → 86 MB |
| serde_json 1.0.157 | 11,793 | 12,068 | 279 | 4 | 75 → 77 MB |
| aho-corasick 1.1.4 | 10,473 | 10,754 | 288 | 7 | 74 → 72 MB |
| bstr 1.12.1 | 5,141 | 5,285 | 148 | 4 | 59 → 57 MB |
| syn 3.0.10 | 86,039 | 157,899 | 73,355 | 1,495 | 274 → 454 MB |
| 1,000 types × 1,000 calls, one file | 11,006 | 1,010,006 | 999,000 | 0 | 85 → 2,541 MB |

syn is the shape that grows: generated files with hundreds of `impl`s of one method.

Honest limits: a receiver whose type is a type alias (`input: ParseStream` in syn) is
narrowed to the alias, which has no methods, so it has no edge. No record shape
changed, so `SCHEMA_VERSION` is unchanged; `CACHE_SCHEMA_VERSION` went 53 → 54.
Tests: `tests/integration/call_callee_identity.rs`,
`tests/integration/scan_memory_peak.rs`.

### Attribute-macro route registration (#445)

`eg scan` makes attribute-macro route registration visible to the graph (issue
#445). A routing attribute on a handler (`#[get("/path")]`, `#[post(...)]`, …
for the closed HTTP-method set get/post/put/delete/patch/head/options,
case-insensitive) is captured as an additive optional `route` fact on the
handler `Symbol` node — a `Vec<RouteAnnotation>` of `{method, path}` (method =
uppercased attribute name, path = first string literal), read via the existing
prev-sibling attribute walk with Tree-sitter node walking (never regex),
`#[serde(default, skip_serializing_if)]` and never an identity input. A
route-registration macro in the closed set (`routes![handler_a, handler_b]`,
the Rocket/autumn shape) emits one new `REGISTERS_ROUTE` edge from the Symbol
owning the invocation to each registered handler `Symbol`: the bare handler
identifiers are pulled from the macro's token tree (other macros'
token trees are read for calls only, #709) and resolved repo-wide through the CALLS `DefinitionIndex`
(free-function pool + #440 crate-root confinement), bound ONLY on a UNIQUE
resolution — 0 or ≥2 candidates mint NOTHING (no edge, no diagnostic), the
no-wrong-edge doctrine. `REGISTERS_ROUTE` is code-graph topology (excluded from
evidence-path traversal, classified as codegraph domain) and counts toward a
handler's inbound reference degree in `orientation`/`unreferenced`, so an
attribute-routed handler is no longer misclassified as unreferenced/test-only.
Edges are a route→handler chain lead, never proof of runtime dispatch.
CAPTURED: Rocket/autumn-style method attributes + `routes![…]`. NOT in this
slice: actix/axum method-call registration (`.route(...)`/`.service(...)`),
combined `#[route(..., method = ...)]` attributes, path-qualified handler
references inside the macro, dispatch-semantics modeling, synthetic route
nodes, and URL matching. Bumps codegraph `SCHEMA_VERSION` 7→8 and
`CACHE_SCHEMA_VERSION` 24→25. See `docs/schema/schema-versioning.md` and the
`REGISTERS_ROUTE` row in `docs/prd/0001-codebase-knowledge-graph.md`.

### Crate attribution (#117)

Every code fact now records WHICH CARGO PACKAGE OWNS IT (issue #117). Every
path-bearing code-graph node (`File`, `Module`, `Symbol`, `Import`, `Diagnostic`,
`PanicRiskSite`, `DebtMarker`, `UnsafeSite`, `DependencyDeclaration`, `LintSuppression`, `Change`) carries an
additive optional `crate_attribution`: the owning package NAME plus the
repo-relative path of the owning `Cargo.toml`, or a closed-set reason no package
owns it. Before this the graph was a flat pool of files — every fact had a
`repo_relative_path` but nothing named the package — so an agent in a workspace
monorepo fell back to path-prefix guessing (#83), which conflates a directory
with a package and cannot name it. The rule is NEAREST ENCLOSING MANIFEST: the
ancestor-directory walk runs nearest-first to the repo root and resolves at the
first `Cargo.toml`, so a crate vendored inside another crate owns its own
subtree; containment is SEGMENT-AWARE, so `crates/alpha` never claims
`crates/alphabet/x.rs`. A VIRTUAL workspace root (`[workspace]`, no `[package]`)
declares no package and is WALKED PAST, matching Cargo; every other manifest form
STOPS the walk FAIL-CLOSED (`unnamed_package` / `unparseable_manifest` /
`manifest_unreadable` / `unusable_manifest` — the last covering the forms Cargo
refuses to load: a manifest carrying NEITHER `[package]` nor `[workspace]`, a
virtual manifest carrying a package-only section, one whose `[package]` table
wrong-types a KNOWN field (the `x.workspace = true` INHERITANCE table is
accepted wherever Cargo accepts it, since rejecting it would un-attribute every
inheriting workspace; the field table models Cargo's DESERIALIZER and not its
feature gates, because Cargo type-checks BEFORE gating and a scan cannot know
which channel or `cargo-features` a crate builds under — so the nightly-gated
`default-target`/`metabuild` and `build`'s `multiple-build-scripts` array are
type-checked but their well-typed values ACCEPTED, since refusing them would
un-attribute real nightly crates), and one whose `[workspace]`
table wrong-types a KNOWN field (`members`/`exclude`/`default-members` arrays of
strings, `resolver` a string, `package`/`dependencies`/`lints` tables — each
verified against real `cargo metadata`, while `metadata` takes any type and an
unknown key is tolerated), so `[workspace]` presence alone is NOT enough to be
walked past; the residual is VALUE-level validation, which this resolver does
not reimplement), because inheriting an ancestor's name across a broken or
nameless boundary would FABRICATE a package attribution — the one thing the issue
forbids outright. The name is READ from `[package].name`, never derived from a
directory name and never sanitized from a Cargo-invalid one. ABSENT-FIELD ≠
UNATTRIBUTED: an absent field means attribution is UNKNOWN, while a present
`status: unattributed` means it WAS computed and there is provably no owner —
collapsing the two would turn an unknown into a fabricated "proven ownerless"
claim, the same distinction `embedding_identity_unrecorded` exists to draw.
Absence has TWO causes and the field alone does not separate them: the record
predates #117, OR it was minted by a producer other than the three stamping
paths (`eg capture-tests`, `eg resolve-frames`, and `eg import-local-tasks` each mint
path-bearing `Diagnostic` records without attribution), so one store written by
one current binary can hold both — read `producer_kind` (#234) to tell them
apart. What presence being a TOTAL function over node kind (an exhaustive
no-wildcard `match`, the #247 completeness invariant) does guarantee is
narrower: WITHIN ONE scan/refresh/replay, an absent field never means "this kind
happens not to be covered". Repo-scoped kinds
(`Repository`/`Commit`/`ScanCoverage`) carry no path and are never attributed;
a `Change` names one path in one commit, so its owning package at that commit IS
meaningful and it IS attributed (the enumeration above is pinned against the
classifier by test, in all three docs that state it). `crate_attribution` is NEVER an identity input, so no record ID moves
FOR THAT REASON and ADR-0004's cross-crate-identity deferral stands — though the
paired `SCHEMA_VERSION` 8→9 bump does re-key every `codegraph:v<N>:` record, so
re-ingesting into an existing v8 store adds a second generation rather than
superseding it (`docs/cli/store-upgrade.md`). One PURE resolver
(`src/crate_attribution.rs` — no `std::fs`, no `Command`, no clock, pinned by
test) serves all three producers, so the working-tree harvest and the Git-object
harvest cannot disagree about the rule: `eg scan` and `eg refresh` stamp it as a
post-extraction pass after every `File`-producing extractor, and `eg scan-history`
resolves against EACH COMMIT'S OWN manifest tree, applied to that commit's slice
only (a whole-graph pass would stamp every historical version with the last
commit's packages), from a SINGLE `ls-tree` per commit with a blob-OID parse memo
— EXCEPT a `Change` recording a DELETION, resolved against the FIRST PARENT's
tree, since a deletion names a path the commit no longer has and a whole-package
removal (manifest + sources in one commit) would otherwise inherit an OUTER
package, claiming the file belonged to one it never did (one extra `ls-tree`,
only for commits that delete; a MERGE resolves each deletion against the parent
that REPORTED it, since `diff-tree -m` discards which parent produced an entry
and a file deleted on a side branch the first parent never had would otherwise
inherit an outer package).
Attribution is deliberately NOT cached — a source file byte-identical to its
cached version whose `Cargo.toml` was renamed still re-attributes on refresh, so
`eg refresh` and a full `eg scan` of one tree agree exactly. `eg query symbol`
and `eg query symbols` gain `--package <NAME>` (spelled `--package`, NOT
`--crate`: `eg query who-imports --crate` already means module-path unification),
matched EXACTLY with no case folding or `-`/`_` normalization. The two verdicts read DIFFERENT
corpora: KNOWN-NESS is typo protection evaluated CORPUS-WIDE (a real package
owning nothing at the queried commit/instant stays known and yields the ordinary
exit 2, since narrowing it would omit a package the store carries and blame a
spelling that was right), while AMBIGUITY is silent-merge protection evaluated
over the corpus the ANSWER is computed from and at the CURRENT version of each
record (a package two repositories held at different times but only one holds at
HEAD is not ambiguous for a HEAD-anchored answer; `--all-history` widens the
corpus and refuses again). A selector no
package carries exits 1 with `unknown_package_selector` + sorted
`known_packages`, DISTINCT from exit 2 "known package, zero matching rows" AND
from exit 1 `crate_attribution_unavailable` (a corpus carrying no attribution at
all — a capability gap whose remedy is a re-scan, not a spelling fix), so a
typo is never a silent empty answer; a name owned by ≥2 repositories in a shared
store exits 1 `ambiguous_package_selector` rather than silently merging them; and
`--package --daemon` exits 1 `unsupported_combination` (the daemon's symbol
projection carries no attribution and already omits
`visibility`/`signature`/`doc`) rather than answering a different question. The
`--package` FORCES the whole-corpus load, opting out of the #447 sidecar-index
fast path exactly as `--repo` does: both the `known_packages` enumeration and
the cross-repository ambiguity verdict need global knowledge a one-symbol index
closure cannot supply — a package owned by two repositories where only ONE
defines the queried symbol looks unambiguous inside the narrowed closure, so the
lane would return rows where a cold scan refuses, and an answer that changes
with the presence of an `.idx` file would break the index's documented contract
of being a pure access-path optimization. A value READ BACK from a store or
graph is operator-controlled (#104 doctrine), so every DERIVED claim — scoping,
the package catalog, the text render — re-checks that the value is one the
resolver could have PRODUCED, in BOTH directions. That question is asked of the
RECORD as well as the value: the node KIND must be one the resolver stamps, per
the same exhaustive `carries_crate_attribution` classifier that decides presence
at production, because a repo-scoped `Commit`/`ScanCoverage`/`Repository` (or any
agent-authored node) bearing the field is as un-producible as a manifest that
encloses nothing — and NOT inert, since it resolves to an owning repository like
any other record, so one forged in repo B added B as an owner of a package only
repo A holds and the AMBIGUITY verdict then REFUSED an answerable query, while
the same read could mask a pre-#117 corpus as a mere spelling miss (both arms go
through ONE record-level boundary so the check cannot be applied to one and
forgotten on the other). An ownership claim further needs a
Cargo-valid package NAME (the same `package_name_is_valid` rule that gated it at
production, shared not re-derived) plus a manifest path that both has the shape
the ancestor walk produces AND actually ENCLOSES the record citing it — the RECORD path being
re-checked by the same shape rule first, since the ancestor walk ends at the
repo root and a `..` segment reads as an ordinary ancestor, so an escaping path
would otherwise be "enclosed" by the very directory it escapes (a node at
`crates/beta/src/lib.rs` citing `crates/alpha/Cargo.toml` is a pairing no walk
produces; containment reuses the walk's own segment-aware ancestor enumeration,
so a manifest's self-attribution and a repo-root manifest both still pass) (relative, `/`-separated, no `.`/`..`/empty segment, no
Windows drive prefix, last segment `Cargo.toml`) — the test being what the walk
could have PRODUCED, so a backslash, a non-drive colon, and a control character
are all ALLOWED, being ordinary Unix filename bytes the NUL-delimited git
listings deliver intact — NUL ALONE is rejected, being the one byte POSIX
forbids in a filename and the delimiter of those listings, so it provably names
nothing; rejecting them dropped the manifest fact and the
subtree INHERITED AN OUTER PACKAGE, the fabrication this feature exists to
prevent. Text-output safety is discharged at the RENDER (the manifest path is
control-sanitized, never truncated), not by refusing to record a real
directory; Windows-shaped forgeries still fail the last-segment and
drive-prefix rules,
and the NEGATIVE claim needs the full unattributed shape (status
`unattributed`, a reason, and NEITHER string) — because "provably no owning
package" is a FACT, not a fallback for a value that failed the positive check.
A value failing either owns nothing AND proves nothing, and is OMITTED from
every surface that presents it — the text render, the package catalog,
`--package` filtering, AND the `--format json` row — so it reads exactly like an
ABSENT attribution (UNKNOWN). JSON is gated too because it is the MACHINE
contract, where a fabricated ownership claim does the most damage: an agent
consuming the row will not re-derive the enclosure rule. The stored bytes stay
inspectable via `eg export`/raw JSONL, neither of which is a derived answer.
Rows appear in
both `--format json` and `--format text` (an absent field prints NOTHING — never
"unattributed", which would fabricate a negative fact), are allow-list only
(package name, manifest path, closed-set reason — a TOML parse-error message is
DROPPED because it can echo manifest body text), strictly read-only and local
(no `cargo build`/`check`/`metadata`, no network; history reads Git objects
without touching the checkout), and byte-identical across runs, across record
order, and across the repository's absolute location. EPISTEMIC LIMIT, stated
verbatim in the docs and carried as `crate_attribution_disclaimer` on every
`--package`-scoped row: attribution is nearest-enclosing-manifest directory
containment, never proof the file is compiled into that package — so a
`[lib]/[[bin]] path` override or `#[path]` module escaping the package directory
is misattributed by containment, an orphan `.rs` no `mod` reaches is attributed
anyway, and a `.py`/`.ts`/`.go` file inside a crate dir IS attributed to that
Cargo package. CAPTURED: the owning package name + manifest handle. NOT in this
slice: cross-crate canonical symbol identity, workspace membership,
versions/features/editions, Cargo target roles (lib/bin/test/bench/example),
inter-crate dependency resolution, non-Cargo build systems, `--package` on other
lanes, and daemon/MCP parity. Also fixes a latent history bug this would have
inherited: `src/history.rs::git_output` set no `core.quotePath=false`, so
`ls-tree` C-quoted a non-ASCII path (`crates/café/src/lib.rs`), the subsequent
blob read failed, and an entire real directory vanished from the graph. Bumps
codegraph `SCHEMA_VERSION` 8→9 and `CACHE_SCHEMA_VERSION` 25→26. See
`docs/cli/crate-attribution.md` and `docs/cli/store-upgrade.md`.

## Query lanes

### Command examples and corpus scope (#427)

Query commands (local JSONL graph, no network):

Corpus scope (issue #427): every query lane discloses the corpus its answer was computed over
via the envelope fields `corpus_mode` (`head_anchored`/`union`/`commit_pinned`/`single_snapshot`),
`corpus_mode_source`, and `corpus_disclaimer`. Current-state code lanes default to HEAD-anchored
over a `scan-history` store; the flipped lanes (`deps`, `transitive-callers`, `transitive-callees`,
`path`, `who-imports`, plus issue #456's `change-impact`, `cycles`, `evidence-path`, `context`,
`subsystem`, `symbol`, `failures`, `unsafe-sites`, `unwrap-expect`, `debt-markers`) expose
`--all-history` (union) / `--at-head` (force head), mutually exclusive with each other and with
`--at`/`--as-of` where offered (exit 1 `unsupported_combination`); `symbol` discloses the corpus
per NDJSON row rather than on an envelope. History-analysis lanes are union by design. When a
`scan-history` window leaves the stamped HEAD out, HEAD-anchored lanes read the newest indexed
commit instead, unless the store also holds working-tree records (issue #616). The full
contract is documented once in `docs/cli/corpus-modes.md`.

History windows (issue #627, ADR 0016): `--max-commits` / `--commits-since` never make a stored
commit look absent. A window that leaves out a commit named by `--at`, `--as-of` or a range is
refused with `commit_outside_history_window`, and a window that holds no stored commit with
`empty_history_window` (both exit 2, JSON envelope on stdout in every `--format`).

```powershell
# Symbol-level cross-domain context
cargo run -- query context <symbol_name> --graph graph.jsonl

# Subsystem-scoped cross-domain context (issue #83)
cargo run -- query subsystem src/adapters --graph graph.jsonl   # exit 0 on match
cargo run -- query subsystem src/nonexistent --graph graph.jsonl  # exit 2 (no_match)
cargo run -- query subsystem "" --graph graph.jsonl               # exit 1 (malformed_prefix)

# Change-impact blast-radius leads for a symbol or file (issue #76)
cargo run -- query change-impact <symbol_name> --graph graph.jsonl        # exit 0 on match
cargo run -- query change-impact src/lib.rs --graph graph.jsonl           # file handle
cargo run -- query change-impact codegraph:v1:zzz --graph graph.jsonl     # exit 1 (Unsupported)
cargo run -- query change-impact does_not_exist --graph graph.jsonl        # exit 2 (no_match)
cargo run -- query change-impact <symbol_name> --graph graph.jsonl --depth 2  # wider neighborhood

# Transitive inbound callers with call paths (issue #139)
cargo run -- query transitive-callers <symbol_name> --graph graph.jsonl       # exit 0 (even when empty)
cargo run -- query transitive-callers <ambiguous_name> --graph graph.jsonl    # exit 1 (candidates listed)
cargo run -- query transitive-callers does_not_exist --graph graph.jsonl      # exit 2 (no_match)
cargo run -- query transitive-callers <symbol_name> --graph graph.jsonl --max-depth 3
cargo run -- query transitive-callers <symbol_name> --graph history.graph.jsonl --at <sha>  # commit view

# Transitive outbound callees/dependencies with paths (issue #253)
cargo run -- query transitive-callees <symbol_name> --graph graph.jsonl       # exit 0 (even when empty)
cargo run -- query transitive-callees <ambiguous_name> --graph graph.jsonl    # exit 1 (candidates listed)
cargo run -- query transitive-callees does_not_exist --graph graph.jsonl      # exit 2 (no_match)
cargo run -- query transitive-callees <symbol_name> --graph graph.jsonl --max-depth 3
cargo run -- query transitive-callees <symbol_name> --graph history.graph.jsonl --at <sha>  # commit view

# Directed shortest call path between two symbols with a citable witness (issue #225)
cargo run -- query path <from_symbol> <to_symbol> --graph graph.jsonl        # exit 0 (path_found)
cargo run -- query path <to_symbol> <from_symbol> --graph graph.jsonl        # exit 2 (no_path; direction honored)
cargo run -- query path <ambiguous_name> <to_symbol> --graph graph.jsonl     # exit 1 (candidates listed)
cargo run -- query path does_not_exist <to_symbol> --graph graph.jsonl       # exit 2 (no_match)
cargo run -- query path <symbol> <symbol> --graph graph.jsonl                # exit 0 (trivial zero-hop path)
cargo run -- query path <from_symbol> <to_symbol> --graph history.graph.jsonl --at <sha>  # commit view

# Direct outbound dependencies of a symbol (issue #123)
cargo run -- query deps <symbol_name> --graph graph.jsonl          # exit 0 (even when empty)
cargo run -- query deps <ambiguous_name> --graph graph.jsonl       # exit 1 (candidates listed)
cargo run -- query deps does_not_exist --graph graph.jsonl         # exit 2 (no_match)
cargo run -- query deps <symbol_name> --graph history.graph.jsonl --at <sha>  # commit view

# Files that import a module path (issue #444)
cargo run -- query who-imports serde::Serialize --graph graph.jsonl   # exit 0 (>=1 importer)
cargo run -- query who-imports foo::bar --graph graph.jsonl           # segment-aware: not foo::barbell
cargo run -- query who-imports mycrate::foo --crate mycrate --graph graph.jsonl  # unify crate:: with mycrate::
cargo run -- query who-imports nonexistent::module --graph graph.jsonl  # exit 2 (no_match)
cargo run -- query who-imports "" --graph graph.jsonl                 # exit 1 (malformed_module_path)

# Scope a symbol answer to one owning Cargo package (issue #117)
cargo run -- query symbol handle --graph graph.jsonl --package alpha   # exit 0 (one crate's rows)
cargo run -- query symbols "*" --graph graph.jsonl --package alpha     # the crate's whole symbol surface
cargo run -- query symbols "*" --data-dir .egregore --package util --repo acme/widget  # intersect with --repo
cargo run -- query symbol handle --graph graph.jsonl --package alfa    # exit 1 (unknown_package_selector)
cargo run -- query symbol only_in_alpha --graph graph.jsonl --package beta  # exit 2 (known package, no match)

# Symbols that construct a type via a `Type { … }` literal (issue #471)
cargo run -- query who-constructs Deal --graph graph.jsonl            # exit 0 (>=1 constructor)
cargo run -- query who-constructs Deal --graph history.graph.jsonl --all-history  # union of all snapshots
cargo run -- query who-constructs Lonely --graph graph.jsonl          # exit 2 (no_match: zero constructors)
cargo run -- query who-constructs "" --graph graph.jsonl             # exit 1 (malformed_type_handle)

# Recency-ordered digest of one repo's recent agent sessions (issue #112)
cargo run -- query sessions repo-a --graph graph.jsonl               # exit 0 (rows, or explicit no_sessions)
cargo run -- query sessions acme/widget --data-dir .egregore --limit 10
cargo run -- query sessions no-such-repo --graph graph.jsonl         # exit 1 (unknown_repository_selector)

# Symbol- and file-level deltas across a commit range (issue #118)
cargo run -- query deltas <base_sha> <head_sha> --graph history.graph.jsonl  # exit 0 on match
cargo run -- query deltas <sha> <sha> --graph history.graph.jsonl            # exit 1 (identical_endpoints)
cargo run -- query deltas ffffffffffff <head_sha> --graph history.graph.jsonl # exit 2 (missing_commit)

# Runtime error-signature deltas across a commit range (issue #326)
cargo run -- query log-deltas <base_sha> <head_sha> --graph combined.graph.jsonl  # exit 0 on match
cargo run -- query log-deltas <sha> <sha> --graph combined.graph.jsonl            # exit 1 (identical_endpoints)
cargo run -- query log-deltas ffffffffffff <head_sha> --graph combined.graph.jsonl # exit 2 (missing_commit)

# One error signature's full cross-domain context bundle (issue #324)
cargo run -- query error-context log:v3:<hex> --graph combined.graph.jsonl        # exit 0 (record ID)
cargo run -- query error-context <hex_prefix> --graph combined.graph.jsonl        # exit 0 unique / exit 1 ambiguous
cargo run -- query error-context <symbol_name> --graph combined.graph.jsonl       # exit 0 (frames resolved to it)
cargo run -- query error-context <handle> --graph combined.graph.jsonl --at <sha> # re-resolve frames at a commit view
cargo run -- query error-context <handle> --graph combined.graph.jsonl --as-of <instant>  # bound occurrence view
cargo run -- query error-context <handle> --graph g.jsonl --protected-store .egregore/protected  # read-time protected join
cargo run -- query error-context does_not_exist --graph combined.graph.jsonl      # exit 2 (no_match)

# One cross-domain evidence witness path between two record handles (issue #247)
cargo run -- query evidence-path <source_id> <target_id> --graph graph.jsonl   # exit 0 on a witness path
cargo run -- query evidence-path <source_id> <target_id> --data-dir .egregore  # embedded, read-only
cargo run -- query evidence-path <id> <id> --graph graph.jsonl                 # exit 1 (identical_endpoints)
cargo run -- query evidence-path <live_a> <live_b> --graph graph.jsonl         # exit 1 (no_path) when disconnected
cargo run -- query evidence-path <missing> <target> --graph graph.jsonl        # exit 2 (endpoint_not_found)
cargo run -- query evidence-path <tombstoned> <target> --graph graph.jsonl     # exit 2 (endpoint_tombstoned)

# A file's defined-symbol set at a past commit or instant (issue #158)
cargo run -- query file src/lib.rs --graph history.graph.jsonl --at <commit_sha>             # exit 0 on match
cargo run -- query file src/lib.rs --graph history.graph.jsonl --as-of 2026-01-02T00:00:00Z  # exit 0 on match
cargo run -- query file src/nope.rs --graph history.graph.jsonl --at <commit_sha>            # exit 2 (unknown_path)
cargo run -- query file src/lib.rs --graph history.graph.jsonl --tx-as-of <instant>          # exit 1 (not_implemented)

# Ranked historical co-change partners for a file (issue #153)
cargo run -- query coupling src/lib.rs --graph history.graph.jsonl            # exit 0 (even when empty)
cargo run -- query coupling src/lib.rs --graph history.graph.jsonl --min-support 5 --limit 10
cargo run -- query coupling src/lib.rs --graph history.graph.jsonl --base <sha> --head <sha>
cargo run -- query coupling src/lib.rs --graph history.graph.jsonl --at <sha>   # history as of one commit
cargo run -- query coupling src/nope.rs --graph history.graph.jsonl            # exit 2 (unknown_file)

# One symbol's full evolution timeline across commit history (issues #96, #215)
cargo run -- query lifeline <symbol_name> --graph history.graph.jsonl     # exit 0, NDJSON events
cargo run -- query lifeline does_not_exist --graph history.graph.jsonl    # exit 2 (unknown_symbol)
cargo run -- query lifeline <symbol_name> --graph history.graph.jsonl --format text  # timeline view

# Externally-reachable public API surface (issue #213)
cargo run -- query public-api --graph graph.jsonl                 # exit 0 (even when surface is empty)
cargo run -- query public-api --graph graph.jsonl --repo acme/widget  # scope one repo; bad selector exits 1

# Public-API surface changes across a commit range (issue #157)
cargo run -- query public-api-deltas <base_sha> <head_sha> --graph history.graph.jsonl  # exit 0 on match
cargo run -- query public-api-deltas <sha> <sha> --graph history.graph.jsonl            # exit 1 (identical_endpoints)
cargo run -- query public-api-deltas ffffffffffff <head_sha> --graph history.graph.jsonl # exit 2 (missing_commit)
cargo run -- query public-api-deltas <base> <head> --graph history.graph.jsonl --include-internal --callers

# Undocumented public API symbols — doc-debt triage (issue #257)
cargo run -- query undocumented --graph graph.jsonl               # exit 0 (even when nothing is undocumented)
cargo run -- query undocumented --graph graph.jsonl --limit 20 --format text
cargo run -- query undocumented --graph graph.jsonl --include-private  # whole-crate doc audit

# Per-file ownership shares and bus factor from Git authorship (issue #245)
cargo run -- query ownership --graph history.graph.jsonl                    # exit 0 (even when surface is empty)
cargo run -- query ownership src/lib.rs --graph history.graph.jsonl         # one file
cargo run -- query ownership --graph history.graph.jsonl --at <sha>         # ownership as-of a commit
cargo run -- query ownership does/not/exist.rs --graph history.graph.jsonl  # exit 2 (unknown_path)
cargo run -- query ownership --graph history.graph.jsonl --as-of not-a-time # exit 1 (malformed_timestamp)

# Zero-inbound-reference prune-triage leads (issue #113)
cargo run -- query unreferenced --graph graph.jsonl               # exit 0 (even when no candidates)
cargo run -- query unreferenced --graph graph.jsonl --repo acme/widget  # scope one repo; bad selector exits 1

# TODO/FIXME/HACK/XXX debt-comment marker inventory (issue #218)
cargo run -- query debt-markers --graph graph.jsonl                         # exit 0, full inventory
cargo run -- query debt-markers --graph graph.jsonl --path src/adapters     # subsystem-scoped
cargo run -- query debt-markers --graph graph.jsonl --path src/nonexistent  # exit 2 (scope_not_found)
cargo run -- query debt-markers --graph history.graph.jsonl --at <commit>   # pinned valid-time view

# Unsafe-code surface inventory (issue #222)
cargo run -- query unsafe-sites --graph graph.jsonl                       # exit 0, full inventory + count
cargo run -- query unsafe-sites --graph graph.jsonl --path src/ffi        # subsystem-scoped
cargo run -- query unsafe-sites --graph graph.jsonl --path src/nonexistent  # exit 2 (scope_not_found)
cargo run -- query unsafe-sites --graph history.graph.jsonl --at <commit>   # pinned valid-time view

# file:line location → smallest enclosing symbol (issue #151)
cargo run -- query at src/lib.rs:42 --graph graph.jsonl           # exit 0 on match
cargo run -- query at src/lib.rs:2 --graph graph.jsonl            # exit 2 (no_enclosing_symbol)
cargo run -- query at src/lib.rs:42 --graph history.graph.jsonl --at <sha>  # spans as of that commit
cargo run -- query at src/lib.rs --graph graph.jsonl              # exit 1 (malformed_location)

# file:line position → innermost symbol + its query-context bundle (issue #212)
cargo run -- query locate src/lib.rs:42 --graph graph.jsonl       # exit 0, symbol + context bundle
cargo run -- query locate src/lib.rs:2 --graph graph.jsonl        # exit 2 (no_enclosing_symbol)
cargo run -- query locate src/lib.rs:9999 --graph graph.jsonl     # exit 2 (line_out_of_range)
cargo run -- query locate src/lib.rs:42 --graph history.graph.jsonl --at <sha>       # spans as of a commit
cargo run -- query locate src/lib.rs:42 --graph history.graph.jsonl --as-of <instant> # spans as of an instant
cargo run -- query locate src/lib.rs --graph graph.jsonl          # exit 1 (malformed_location)

# Declared Cargo dependencies with lockfile resolution (issue #180)
cargo run -- query manifest-deps --graph graph.jsonl                # exit 0 (even when surface is empty)
cargo run -- query manifest-deps --graph graph.jsonl --name serde   # direct "do we depend on X?" lookup
cargo run -- query manifest-deps --data-dir .egregore --format text # store-backed, human-readable

# File churn hotspots over a scan-history store (issue #128)
cargo run -- query churn --graph history.graph.jsonl               # exit 0, ranked files
cargo run -- query churn --graph history.graph.jsonl --limit 10    # cap output (default 50, max 500)
cargo run -- query churn --graph graph.jsonl                       # exit 2 (no_history: not a history store)

# Symbol dormancy triage: least-recent last change first (issue #219)
cargo run -- query recency --graph history.graph.jsonl             # exit 0, most dormant first
cargo run -- query recency --graph history.graph.jsonl --limit 10  # cap output (default 50, max 500)
cargo run -- query recency --graph graph.jsonl                     # exit 2 (no_history: current-tree scan)

# Churn x complexity hotspots per symbol over a scan-history store
cargo run -- query hotspots --graph history.graph.jsonl            # exit 0, hottest callables first
cargo run -- query hotspots --graph history.graph.jsonl --limit 10 # cap output (default 20, max 500)
cargo run -- query hotspots --graph graph.jsonl                    # exit 2 (no_history: current-tree scan)

# Public entry points that can reach a production panic
cargo run -- query panic-reach --graph graph.jsonl                 # exit 0, most exposed entry points first
cargo run -- query panic-reach --graph graph.jsonl --max-depth 0   # only entry points that panic in their own body
cargo run -- query panic-reach --graph clean.graph.jsonl           # exit 2 (no_panic_sites)

# Public entry points that can reach unsafe code, safe wrappers first
cargo run -- query unsafe-reach --graph graph.jsonl                # exit 0, safe wrappers first
cargo run -- query unsafe-reach --graph graph.jsonl --max-depth 0  # only entry points with unsafe in their own body
cargo run -- query unsafe-reach --graph clean.graph.jsonl          # exit 2 (no_unsafe_sites)

# Locked dependencies with a known advisory, ranked by exposure
cargo run -- query advisories --graph graph.jsonl --advisory-db /tmp/advisory-db               # exit 0, strongest exposure first
cargo run -- query advisories --graph graph.jsonl --advisory-db /tmp/advisory-db --name zstd   # one crate
cargo run -- query advisories --graph graph.jsonl --advisory-db /tmp/empty                     # non-zero (advisory_db_unrecognized)

# Transitive lock packages with a known advisory, walked back to the direct dependency
cargo run -- query advisory-paths --graph graph.jsonl --lockfile Cargo.lock --advisory-db /tmp/advisory-db   # exit 0, via_referenced_dependency first
cargo run -- query advisory-paths --graph graph.jsonl --lockfile missing.lock --advisory-db /tmp/advisory-db # non-zero (lockfile_unreadable)

# Producer-identity drift audit against the current binary (issue #234)
cargo run -- query producer-drift --graph graph.jsonl                  # exit 0 (even with drift)
cargo run -- query producer-drift --data-dir .egregore --repo acme/widget  # scope one repo; bad selector exits 1
cargo run -- query producer-drift --graph graph.jsonl --format text

# Dependency cycles among files over IMPORTS/CALLS edges (issue #138)
cargo run -- query cycles --graph graph.jsonl                     # exit 0 (even when acyclic)
cargo run -- query cycles src/lib.rs --graph graph.jsonl          # only cycles through this node
cargo run -- query cycles does_not_exist --graph graph.jsonl      # exit 2 (no_match)
cargo run -- query cycles codegraph:v1:zzz --graph graph.jsonl    # exit 1 (Unsupported)

# Verification-coverage of the public API surface — covered/uncovered (issue #109)
cargo run -- query verification-coverage --graph graph.jsonl              # exit 0 (capability verdict when no links)
cargo run -- query verification-coverage src/adapters --graph graph.jsonl # scope to a path prefix
cargo run -- query verification-coverage my_symbol --graph graph.jsonl    # scope to a symbol name
cargo run -- query verification-coverage --graph graph.jsonl --limit 50   # per-bucket truncation
cargo run -- query verification-coverage src/nope --graph graph.jsonl     # exit 2 (scope_not_found)
```

### Text renders neutralize control characters (PR #524 and its follow-up)

Every `--format text` line a query lane prints goes through the `text_line!`
funnel in `src/cli/mod.rs`, which replaces each control character with `.`
(`embeddings::sanitized_handle`). Repository content (filenames, comments, Git
metadata) and imported text (GitHub issue titles, transcripts) are stored
faithfully, so the render is where an ANSI/OSC escape or a carriage return must
stop. Covered with tests that drive the real binary: the code lanes in
`tests/integration/text_render_control_chars.rs`, `eg brief`, and the task lanes
(`task-list`, `task-ready`, `task-evidence-gate`; `task-overlap` uses the same
funnel) over a mock `import github` in
`tests/integration/task_render_control_chars.rs`. JSON output needs no change:
`serde_json` escapes control characters.

The follow-up for `query orient`, `query since`, `query symbol --tx-as-of`,
`query belief-timeline`, `query diagram` (all
three renderers: `text`, the default `mermaid`, and `dot`, which also print to
the terminal), `eg repos` and `eg inspect` adds a remote URL in the fixture's
own `.git/config` (it becomes the repository's identity summary and selector)
and an unindexed file extension (it becomes a scan-coverage label). The diagram
and belief-timeline renderers build a string, so they sanitize each stored value
before interpolating it, which also keeps a newline in a filename from forging a
Mermaid or DOT line. The `text_line!` lanes sanitize per printed line, so a
newline inside a value still starts a new line there (honest limit).

### A closed stdout reader exits 141, not a panic

Rust ignores `SIGPIPE`, so before this `eg query … | head` panicked on the next
`println!` ("failed printing to stdout: Broken pipe") and exited `101`, which
reads as a crash. Both binaries install `broken_pipe::install()` first thing in
`main`: that one panic exits `141` (128 + `SIGPIPE`, what a shell reports for a
process the signal killed) and prints nothing. Every other panic, including a
stdout failure that is not a closed pipe (a full disk behind a redirect),
keeps the default hook. The crate forbids `unsafe`, so restoring the default
signal disposition through `libc` is not an option. Covered by
`tests/integration/broken_pipe.rs`, which runs both binaries against a pipe
whose read end is already closed.

### Bare-name suggestions on symbol-handle `no_match` (Wayfinder)

A bare handle (`leaf`) that names no symbol exactly, while live symbols are
named `<qualifier>::leaf` or `<qualifier>.leaf`, answers `no_match` / exit `2`
as before, plus additive `suggestions` (bounded to 10, canonically ordered,
citable), `suggestions_total` and `hint` fields. Never auto-applied (ADR 0007);
qualified, path and record-ID handles and names nothing ends in keep the old
envelope. Pure core: `src/query/name_suggestions.rs`; CLI funnel:
`add_name_suggestions` in `src/cli/mod.rs`; `.idx` misses on a bare name fall
back to the cold read (`src/cli/records.rs`). Tests:
`tests/integration/bare_name_suggestions.rs`. Contract: `docs/cli/query.md`.

### Derived `trust` field on cross-domain answers (#114)

Every record returned by a CROSS-DOMAIN CONTEXT ANSWER carries a single derived
`trust` field (issue #114) — `eg query context`, `subsystem`, `locate` (including
the located `symbol`/`enclosing_chain` anchor rows, shared with `eg query at`),
`semantic-context` (including each match's own anchor row), `task`, `changes`
(EVERY record-shaped section, not just the cross-domain four), `error-context`
(every `Row`, alongside its pre-existing DOMAIN-lookup `trust_class`, which
reads `agent_observation` for any agent claim whatever its evidence), the daemon
`observations_for_symbol` / `criteria_for_task` verbs, and the MCP
`symbol_context` / `task_evidence` tools (the primary agentic consumption path).
All three transports call the SAME derivation, so the RULE cannot drift; the one
caveat is that CLI lanes derive over their corpus-filtered slice while the daemon's
`observations_for_symbol` has no corpus selector (it reads the HEAD-anchored
corpus, the CLI default). Records already carry a `domain` namespace (#3), but `domain` is WHERE a
record lives, not HOW MUCH it should be trusted: an `agent_memory` Observation
may be an unverified guess, a guess backed by a passing verification record, or
one since contradicted — all three sit in one domain, and an answer that mixes
code facts, agent claims, and verification evidence side by side is the one place
that distinction can collapse. The vocabulary is CLOSED (9 values):
`source_derived` (code-graph + semantic-derived facts AND code-graph topology
edges), `verification_evidence`, `agent_verified` / `agent_unverified` /
`agent_contradicted`, `project_state`, `artifact`, `runtime_observation`, and
`other`. The classifier is an EXHAUSTIVE `NodeKind` match with NO wildcard arm
(the #247 completeness invariant), so a new node kind fails to compile until
deliberately classified, and an unclassified kind falls to `other` — NEVER to a
truth-bearing label. Non-agent kinds are labelled from kind alone; the three
agent kinds (`Observation`/`Decision`/`Failure`) route through a private
3-variant `AgentTrust` enum that is STRUCTURALLY unable to return
`source_derived`/`verification_evidence`, resolved in precedence order:
(1) DISPLACED → `agent_contradicted` when the claim is superseded or contradicted
at this snapshot, computed by the SAME `TemporalResolver` that drives
`temporal_status` and the `excluded` section so the two can never disagree (a
supersession cycle counts as displaced, matching `--supersession exclude`; #114's
AC3 folds SUPERSEDES and CONTRADICTS into one label — read it as "displaced", not
"asserts the opposite"); (2) `agent_verified` when the claim cites a LIVE
verification record through a backing relation (`VALIDATED_BY`/`HAS_EVIDENCE`/
`PRODUCED_EVIDENCE`, evidence-link or outgoing edge — literally the same
`backing_verification_records` traversal `--verified-only` uses, ONE
implementation, so the surfaces cannot disagree on WHICH records back a claim)
whose outcome is PASSING (`status` ∈ {`pass`,`passed`,`success`} trimmed +
case-insensitive; when `status` is absent, `exit_code == 0`; anything else fails
CLOSED to unverified rather than overclaiming) AND which provably lives in the
VERIFICATION DOMAIN by its record-ID prefix, not merely by carrying a
verification-shaped kind — `eg write command-evidence` mints `CommandEvidence` with an
`agent_memory:v1:` id and a status derived purely from the agent-supplied
`--exit-code`, so without the domain gate an agent could write its own proof and
have Egregore certify it, violating the standing "an agent-authored claim is
never evidence for itself" invariant (such a record still APPEARS in
`verification_evidence`; it simply confers nothing); (3) otherwise
`agent_unverified`. Contradiction WINS over verification. A tombstoned
verification record confers nothing, and a generic relation (e.g. `RELATES_TO`)
onto a verification record does not verify. Displacement itself is now
LIVENESS-AWARE: `TemporalResolver::build` skips a retracted `SUPERSEDES`/
`CONTRADICTS` edge (and stale earlier edge versions), so a withdrawn
contradiction stops displacing its target instead of marking an otherwise-current
claim `contradicted` forever — this fixes `temporal_status`/`excluded` on every
existing lane too, since they read the same resolver. Honest limit: liveness is
evaluated on the record CARRYING the relationship, so a live `CONTRADICTS` edge
whose source node was separately retracted still displaces. `trust` is a deterministic function
of node kind plus evidence/contradiction edges AT THE QUERIED SNAPSHOT — no wall
clock, no ranking, no numeric confidence (per-observation `confidence` is a
separate, unchanged field) — so re-running an answer over an unchanged store
yields byte-identical labels. LABEL LIMITS: `verification_evidence` marks a
recorded EXECUTION, never proof of correctness or that it passed; `agent_verified`
is a structural fact about citations, never a truth judgement; `source_derived`
never claims the record still matches the working tree (use `--repo-path`);
`project_state` is an issue tracker's claim. The `unresolved` section carries NO
`trust` (its target record is ABSENT — labelling an absence would be
fabrication); the `excluded` diagnostics DO. The older static kind-only
`trust_class` field on non-context lanes (`query memory`, `sessions`,
`transaction-time`, subsystem `log_signatures`) is UNCHANGED; the two vocabularies
agree modulo `source_fact`→`source_derived` and `agent_authored`→the three agent
classes, pinned by a drift-guard test (which also pins `is_verification_kind`
against the `verification_evidence` arm) so changing one classifier without the
other fails the build. SEPARATE KEY COLLISION, documented not fixed: ten
SINGLE-domain lanes (`who-imports`, `who-constructs`, `debt-markers`,
`unsafe-sites`, `unwrap-expect`, `change-impact`, `deps`, `path`,
`transitive-callers`/`callees`, `coupling`) already emit a top-level `trust`
carrying a fixed ROW-CLASS label (`source_fact`, `impact_lead`,
`dependency_lead`, `reachability_lead`, `historical_co_change_lead`) — a
different vocabulary under the same key. Those lanes return one domain, so they
have nothing to disambiguate; `trust` is only comparable within a family, and
unifying would break ten shipped lanes' documented output. See `docs/cli/query.md` and `docs/schema/daemon-query.md`.

### `eg query subsystem` (#83, #325)

`eg query subsystem <prefix>` returns code facts, agent observations, project state, artifacts,
verification evidence, semantic drift, and runtime error signatures for everything under a
repo-relative directory prefix. Path matching is segment-aware: `src/alpha` never bleeds into
`src/alphabet`. Output is a deterministic JSON envelope with trust-separated sections. The
always-present `log_signatures` section (issue #325) lists `ErrorSignature` records (from
`scan-logs`/`resolve-frames`) whose frames resolve under the prefix: a signature appears iff a
`FRAME_RESOLVES_TO` edge labeled `resolved` or `path_only` targets an in-prefix Symbol/File;
`ambiguous`/`unresolved`-only signatures never appear and their dangling targets fall through to
the existing `unresolved` section. Rows carry `trust_class: "runtime_observation"` — runtime
LEADS, not proof — with a bounded redacted `template_excerpt` (never raw log text); an empty
section means "no scanned source resolved here", not "no errors exist". `occurrence_count`
reflects scanned sources only (#361), and `--graph` coalesces cross-scan duplicate-ID signatures
while `--data-dir` retains one record per stable log ID (#363). Over a `scan-history` store this
lane now defaults to the HEAD-anchored corpus (records current at each repository's stamped HEAD;
a record removed before HEAD is excluded); `--all-history` opts into the union of all commit
snapshots (the pre-#456 default) and `--at-head` forces head — mutually exclusive with each other
(exit 1 `unsupported_combination`), and the envelope discloses
`corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (issue #456; see `docs/cli/corpus-modes.md`).

### `eg query context` `drift_history` (#108)

`eg query context <name>` gains a `drift_history` section (issue #108): the queried symbol's
own `SemanticDrift` records — score, before/after commit + valid time, the full
`embedding_model` identity block (the same provider/name/version/dim/content_hash values `eg
query drift` discloses, nested under one `embedding_model` key rather than that command's
flattened `embedding_model_*` fields), and the same resolved `repo_relative_path`/`span`
target handle `eg query drift`'s `DriftResult` carries (present when the target resolves,
omitted otherwise) — resolved via the record's `DriftsFrom` edge, falling back to the drift's
own `target_record_id` when no edge is present. The resolved handle is not cosmetic: the
citation audit (`eg audit citations`) classifies each `drift_history` row by it, so it must
actually be part of the rendered output, not just internal-only resolution. Ordering reuses
`largest_semantic_drifts`'s exact comparator (score descending, then record ID) — filtering to
the matched symbol's own drift records before sorting the small result, not sorting every
drift record in the store on every call — so `drift_history` and `eg query drift` agree
byte-for-byte; `drift_history` is always present (`[]`, never omitted, when the symbol has no
drift), never changes the existing no-match verdict, excludes a tombstoned non-temporal drift
record and one carrying a mistyped `semantic_drift` payload on a non-`SemanticDrift`-kind node,
and is deterministic source-derived evidence that is never mixed into `observations`. The
shared `symbol_context`/`record_context` core computes the section once, so the
`observations_for_symbol` daemon verb (issue #86) returns the identical section, keeping CLI
and daemon answers at parity; `eg query locate` and `eg query semantic-context` are out of
scope for this issue and keep their existing five sections. `eg audit citations`' `context`
workflow shares one drift-classification cache with the `subsystem` workflow so every
`SemanticDrift` record is resolved once per audit run, not once per workflow.

### `eg query change-impact` (#76)

`eg query change-impact <handle>` returns graph-derived impact leads grouped by relation
(`direct_callers`, `direct_callees`, `referencing_files`, `implementation_symbols`,
`containing_context`) for a symbol name, canonical record ID, or repo-relative file path.
Rows are leads to inspect before editing, not proof of breakage. The response is deterministic
and byte-identical across runs. Default depth is 1 (direct neighbors only); use `--depth 2`
for a wider BFS neighborhood. Output is a JSON envelope with an always-present disclaimer.
Over a `scan-history` store this lane now defaults to the HEAD-anchored corpus (records current
at each repository's stamped HEAD; an impact lead removed before HEAD is excluded);
`--all-history` opts into the union of all commit snapshots (the pre-#456 default) and `--at-head`
forces head — mutually exclusive with each other (exit 1 `unsupported_combination`), disclosed via
`corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (issue #456; see `docs/cli/corpus-modes.md`).

### `eg query transitive-callers` (#139)

`eg query transitive-callers <handle>` walks the transitive inbound `CALLS`/`REFERENCES`
closure of a symbol (record ID or exact name) up to `--max-depth` (default 5) and returns
every reachable symbol with its hop distance and one concrete shortest connecting call path
of record-ID/edge-label handles. Cycles terminate deterministically (each symbol reported
once, shortest path); reaching the bound emits a truncation diagnostic counting dropped
frontier nodes per depth. Call-resolution labels (issues #152/#134) propagate along paths:
each row carries the weakest resolution on its chain. Ambiguous names exit 1 listing all
candidate record IDs; `--at`/`--as-of` walk a single-commit history view. Over a
`scan-history` store the default corpus is now HEAD-anchored (records current at each
repository's stamped HEAD); `--all-history` opts into the union of all commit snapshots (the
pre-#427 default) and `--at-head` forces head — mutually exclusive with each other and with
`--at`/`--as-of` (exit 1 `unsupported_combination`), and the envelope discloses
`corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (issue #427; see
`docs/cli/corpus-modes.md`). Output is
newline-delimited JSON (summary envelope line, then one row per line), byte-identical across
runs. Rows are reachability leads, never proof of breakage. See
`docs/cli/transitive-callers.md`.

### `eg query transitive-callees` (#253)

`eg query transitive-callees <handle>` is the outbound mirror of transitive-callers: it walks
the transitive outbound `CALLS`/`IMPLEMENTS`/`IMPORTS`/`REFERENCES` closure of a symbol
(record ID or exact name) up to `--max-depth` (default 5) and returns every reachable node
with its hop distance and one concrete shortest connecting dependency path of
record-ID/edge-label handles running from the anchor out to the node. The `--max-depth=1`
reachable-plus-unresolved result is exactly the `eg query deps` (#123) direct dependency set,
so it carries #123's explicit `unresolved` category: an outbound edge whose target is a
Diagnostic marker, an `unresolved` call, or a missing record is reported there — never
silently dropped and never counted as reachable. Cycles terminate deterministically (each
node reported once, shortest path); reaching the bound emits a truncation diagnostic counting
dropped frontier nodes per depth. Call-resolution labels (issues #152/#134) propagate along
paths: each row carries the weakest resolution on its chain. Ambiguous names exit 1 listing
all candidate record IDs; `--at`/`--as-of` walk a single-commit history view. Over a
`scan-history` store the default corpus is now HEAD-anchored (records current at each
repository's stamped HEAD); `--all-history` opts into the union of all commit snapshots (the
pre-#427 default) and `--at-head` forces head — mutually exclusive with each other and with
`--at`/`--as-of` (exit 1 `unsupported_combination`), and the envelope discloses
`corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (issue #427; see
`docs/cli/corpus-modes.md`). Output is
newline-delimited JSON (summary envelope line, then reachable rows, then unresolved rows),
byte-identical across runs. Rows are reachability leads, never proof of breakage or runtime
behavior. See `docs/cli/transitive-callees.md`.

### `eg query path` (#225)

`eg query path <from> <to>` traces the directed shortest call path between two symbols
(record ID or exact name) and returns one concrete, citable witness: a summary envelope
line followed by one line per hop, each hop citing the from/to `record_id`, `name`, `kind`,
`repo_relative_path`, and `span` plus the `CALLS` edge handle, `resolution`, and
`confidence`. The walk is a directed BFS over `resolved` CALLS edges ONLY — the outbound
call direction — so ambiguous/unresolved CALLS edges (issues #152/#134) and every other
label (`REFERENCES`/`MENTIONS`/`IMPORTS`/`IMPLEMENTS`/containment) are excluded; the
always-present disclaimer states this and that the witness is a reachability LEAD, never
proof of runtime control flow, and a `no_path` verdict is not proof of non-reachability.
Direction is honored (`path A B` and `path B A` are distinct queries); `A == B` is a
trivial `path_found` zero-hop path. Selection is deterministic and byte-stable: among
minimum-hop paths, each node keeps the discovery edge with the lexicographically smallest
`(source_record_id, edge_record_id)` pair as its parent pointer, and the witness is
reconstructed by following those pointers. Both endpoints resolve independently; an
ambiguous name exits 1 listing all candidate record IDs (the `endpoint` field names which
side failed), an unknown/stale endpoint exits 2 (`no_match`/`stale_handle`), and both
endpoints resolving with no directed path is an explicit `no_path` verdict at exit 2.
`--at`/`--as-of` trace a single-commit history view (mutually exclusive). BREAKING CHANGE
(issue #427): with neither selector nor a corpus flag, a scan-history graph/store now defaults
to the HEAD-anchored corpus (records current at each repository's stamped HEAD), so an edge
removed before HEAD yields `no_path` instead of `path_found`. This flips the pre-#427 default,
which read the UNION of all commit snapshots; `--all-history` restores that union and
`--at-head` forces head — mutually exclusive with each other and with `--at`/`--as-of` (exit 1
`unsupported_combination`), matching `deps`/`transitive-callers`/`transitive-callees`. The
envelope discloses `corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (see
`docs/cli/corpus-modes.md`). Read-only over
`--graph`/`--data-dir`, redaction-safe (record IDs, names, paths, spans only), with a
`--format text` mode. See `docs/cli/path.md`.

### `eg query deps` (#123)

`eg query deps <handle>` returns the direct outbound dependencies of a symbol (record ID or
exact name) — its `CALLS`/`IMPLEMENTS`/`IMPORTS`/`REFERENCES` neighbors — each labeled with
the edge type that produced it and carrying a stable record ID, repo-relative file/span
handle, and any `CALLS` resolution status (issues #152/#134). Unresolved targets (a call
with no in-repo definition, or a missing target record) are an explicit `unresolved`
category with a stable reason, never silently dropped. Ambiguous names exit 1 listing all
candidate record IDs; `--at`/`--as-of` return the dependency set at a single-commit history
view. Over a `scan-history` store the default corpus is now HEAD-anchored (records current at
each repository's stamped HEAD, so a dependency removed before HEAD is excluded); `--all-history`
opts into the union of all commit snapshots (the pre-#427 default) and `--at-head` forces head
— mutually exclusive with each other and with `--at`/`--as-of` (exit 1
`unsupported_combination`), and the envelope discloses
`corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (issue #427; see
`docs/cli/corpus-modes.md`). Output is newline-delimited JSON (summary envelope line, then one row per line),
byte-identical across runs, with a `--format text` mode. Rows are dependency leads, never
proof of runtime behavior. See `docs/cli/deps.md`.

### `eg query who-imports` (#444)

`eg query who-imports <module-path>` lists the files that import a `::`-separated module
path (`serde`, `foo::bar`, `crate::query::liveness`) — a read-only lookup over the
extractor-minted `Import` nodes, adding no inbound `IMPORTS` edge and bumping no schema.
Matching is SEGMENT-AWARE PREFIX: an import matches iff the query segments equal the
import's first N segments, so `foo::bar` matches `foo::bar::Baz` and `foo::bar` but never
`foo::barbell`. Each import's path text is first reduced to its module prefix — a trailing
` as <alias>` is stripped, a group `a::b::{C, D}` and a glob `a::b::*` reduce to `a::b`.
Because only real `Import` nodes are consulted, a doc-comment or string mention of the path
produces NO match (the precision win over grep). By default a `crate::`-relative import and an
absolute `<crate>::` import are DISTINCT (and a leading `self`/`super` is matched literally);
pass `--crate <name>` to
rewrite a leading `crate::` in BOTH the query and imports to `<name>::` so the two forms
unify — caller-supplied ground truth, never guessed. Issue #117 gave the graph an owning-package
attribution, but this lane deliberately does NOT consume it: containment-derived ownership is not
the crate-path prefix a `use` resolves against, so `--crate` stays caller-supplied. A leading
`pub`/visibility + `use` (or
bare `use`) keyword prefix the extractor leaves on a re-export node's `name`
(`pub use crate::internal::Widget`) is stripped before matching, so `crate::…` re-export sites
are found (issue #449). Liveness follows the shared
latest-write-wins `Liveness` gate so `--graph` and `--data-dir` agree on tombstoned/revived
imports. An import repeated in one file gives one row per site (issue #623, ADR 0019). This slice has no `--at`/`--as-of`. BREAKING CHANGE (issue #427): over a
`scan-history` graph the lane now defaults to the HEAD-anchored corpus (imports current at each
repository's stamped HEAD), flipping the pre-#427 default that read the UNION of all commit
snapshots (history replay never tombstones a later-removed import, so under the old default an
import present only in an early commit was still returned); `--all-history` restores that union
and `--at-head` forces head — mutually exclusive (exit 1 `unsupported_combination`), and the
envelope discloses `corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (see
`docs/cli/corpus-modes.md`), mirroring `deps`/`path`. Over a `scan` (current-tree) graph the
answer is current state directly. Output is a deterministic NDJSON envelope (`query_path`, optional `crate_name`,
`total_importers`, disclaimer) then one `source_fact` row per importer carrying a stable
`record_id` + repo-relative `repo_relative_path`/`span` + the raw `import_path`; sorted by
path, start line, then record ID and byte-identical across runs and across `--graph` vs
`--data-dir`. Exit 0 on a match, exit 2 (`no_match`) for a well-formed query with zero
importers, exit 1 (`malformed_module_path`) for an empty/leading-or-trailing-`::`/empty-
interior-segment/whitespace-bearing path. Rows are import-site leads, never proof the
imported item is used. See `docs/cli/who-imports.md`.

### `eg query who-constructs` (#471)

`eg query who-constructs <Type>` lists the symbols that construct a type via a
`Type { … }` struct/enum literal — a read-only lookup over the extractor-minted
`CONSTRUCTS` edges (PR #467 / issue #443), the inbound type-anchored mirror of
`deps` and the symmetric partner to `who-imports`. It is the dedicated,
first-class form of the `construction_sites` group `eg query change-impact`
already surfaces: both read the same edges and expose the same `e0063_risk`
signal. The `<Type>` handle resolves as an exact type NAME or a canonical record
ID via the shared symbol resolver (a file/task/other non-symbol handle is
unsupported, exit 1; an empty handle is `malformed_type_handle`, exit 1; a name
matching more than one live type is ambiguous, exit 1 with all candidate record
IDs). Each row cites the constructing symbol's stable `record_id` +
`repo_relative_path`/`span` + the producing `edge_record_id`, plus `e0063_risk`
(`true` when at least one collapsed site uses the exhaustive, non-`..base`
literal form that fails to compile — rustc E0063 — when a required field is
added; `false` when every site used struct-update `..base`/FRU, which stays
valid; derived as `is_exhaustive.unwrap_or(true)`, so a legacy edge with no
marker is conservatively risky) and the raw `is_exhaustive` marker. Construction
is caller-granularity: per-site spans collapse to the constructing symbol, same
as `CALLS`, and a constructor that builds the type more than once appears once.
Liveness is the shared latest-write-wins `Liveness` gate (tombstoned
constructors excluded, revived ones included, latest edge version supplies the
row), so `--graph` and `--data-dir` agree and are byte-identical. Over a
`scan-history` store the corpus DEFAULTS to HEAD-anchored (sites current at each
repository's stamped HEAD); `--all-history` opts into the union and `--at-head`
makes the default explicit — mutually exclusive with each other and with
`--at`/`--as-of` (exit 1 `unsupported_combination`), and the envelope discloses
`corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (issue #427; see
`docs/cli/corpus-modes.md`). Output is a deterministic NDJSON envelope
(`handle`, resolved `target`, `total_constructors`, disclaimer) then one
`source_fact` row per constructor, sorted by path, start line, then record ID.
Exit 0 on a match, exit 2 (`no_match`) for a well-formed type with zero live
constructors. Rows are construction-site LEADS and `e0063_risk` an actionable
signal, never proof a specific field addition breaks. See
`docs/cli/who-constructs.md`.

### `eg query sessions` (#112)

`eg query sessions <repo>` returns a recency-ordered digest of the recent agent sessions
recorded for one repository (issue #112) — the resume-a-repo lane, and the lighting-up of the
formerly reserved `agent_sessions_for_repo` daemon verb (both transports serialize the SAME
core digest, so they cannot drift). One row per live `AgentSession` whose members cite code in
the selected repo: agent/session handles, derived time bounds (min/max member `observed_at`;
sessions have no native time fields), run outcome/exit_reason parsed ONLY from the exact
producer template `AgentRun outcome=<X> exit_reason=<Y>` with a charset gate (anything else is
`outcome_unrecorded`, zero runs is `run_absent` — never fabricated), referenced Tasks with
their validated `status` (labeled `project_state`; rows themselves are `agent_authored` — an
agent CLAIM, never verification or proof of completion), and distinct-record-ID counts of
Observation/Decision/Failure (`lesson` is always `null` + disclosed under
`unsupported_count_kinds` — no `Lesson` NodeKind exists). Membership is EDGE-DERIVED only
(`AUTHORED_BY`/`SESSION_OF`, ≤3 hops, both canonical and legacy trajectory shapes); a record
merely stamped with a matching `session_id` string is NOT a member
(`unlinked_session_stamped_records` diagnostic). Repo scope is derived, never guessed: member
code citations (`MENTIONS_SYMBOL`/`TOUCHED_FILE`/`OBSERVES`/`FAILED_ON`, edge records AND
on-node evidence links) plus one `REFERENCES_TASK`→Task→code hop, all resolved through
`RepositoryIndex::owner_of`; a session with no derivable repo is excluded from every digest
under `unresolved_repository_scope`, and cross-repo sessions truthfully appear in each repo's
digest with the full `repository_scope` set. `scope_basis` is the sorted UNION, while
`scope_basis_by_repository` gives the basis set PER repository — so a session code-citing repo
A and reaching repo B only through a task never claims `code_citation` in B's digest. Every
row also carries `aggregation_scope: "whole_session"`, DISCLOSING that counts/runs/tasks/time
bounds aggregate over the session's full edge-derived membership regardless of the queried
repository (this slice discloses rather than computing per-repo counts). Ordering:
`last_activity` DESC (absent sorts last), tie-break session record ID ASC, by the ORIGINAL
parsed instant — bounds render with `SecondsFormat::AutoSi` so importer millisecond precision
survives instead of collapsing into an artificial tie; `--limit` default 20 max 200 truncates
after ordering with `results_truncated`, and row-scoped diagnostics are harvested from the
SURVIVING rows only, so a truncated answer never cites a session/run it does not contain.
Output is allow-list only (IDs, handles, enums, bounded counts, structured summary labels +
BLAKE3 hashes — never raw transcript/summary/task-title text; a run's `observed_at` is
re-rendered from the parsed value, never forwarded verbatim), strictly read-only (`--data-dir`
reads a throwaway copy), byte-identical across runs, exit 0 for rows or the explicit
`no_sessions` empty. No temporal selectors in this slice. See `docs/cli/agent-sessions.md`.

### `eg query deltas` (#118)

`eg query deltas <base> <head>` returns the observed structural deltas between two commit
handles (full SHA or unique prefix) from a `scan-history` graph or embedded store, grouped by
stable change class (`added_symbols`, `removed_symbols`, `modified_symbols`, `added_files`,
`removed_files`, `modified_files`, plus an `unresolved` diagnostic group). Renames surface as
a removed+added pair. Each row carries a stable record ID, schema version, path, span when
available, and the introducing commit with its valid time. Semantic drift inside the range is
folded in where drift records exist and marked unavailable otherwise. Rows are observed
deltas, never proof of behavior change; the response is deterministic and byte-identical
across runs. See `docs/cli/deltas.md`.

### `eg query log-deltas` (#326)

`eg query log-deltas <base> <head>` classifies runtime error-signatures across a commit range
(issue #326), composing the #118 range mechanics with the #319/#320 `ErrorSignature`
valid-time model and the #322 `FRAME_RESOLVES_TO` edges. It derives a valid-time window from
the committer dates of the range commits (`window_start`/`window_end` = min/max) and sorts
every in-scope signature into a closed, mutually exclusive 3-class set by precedence:
`new_signatures` (`window_start <= first_seen <= window_end` — the regression signal, even for
a signature that also ceased in-window), `ceased_signatures` (existed before the range,
`last_seen < window_end`), and `continuing_signatures` (existed before, `last_seen >=
window_end`). A signature first observed after the window (`first_seen > window_end`) is
out-of-range and excluded from all three classes. Each `new_signatures` row joins its
`FRAME_RESOLVES_TO` targets against the reused `range_deltas` symbol groups into
`overlapping_symbol_deltas` (never re-derived). Per-window occurrence counts come from the
signature's `LogOccurrenceBucket` records via `AGGREGATES` edges (`base_window_occurrences`/
`head_window_occurrences` = buckets at/before each endpoint's committer date); a signature
with no linked buckets falls back to its aggregate `occurrence_count` with
`occurrence_source: aggregate_only` — counts are never fabricated. Since schema v3 (issue #364)
each `LogOccurrenceBucket` carries a sorted `occurrence_timestamps` list, so per-window counts
are ENDPOINT-EXACT: only timestamps at or before the endpoint (by parsed UTC instant) are
counted, so a bucket straddling a mid-hour endpoint is sub-divided at the instant instead of
counted whole. A legacy `log:v2:` bucket has empty `occurrence_timestamps` and falls back
per-bucket to the hour-bucket rule (counted whole when `bucket_start <= endpoint`, may over-count
by up to one bucket width; the "fully-before" predicate is deliberately not used — it would
under-count). The `occurrence_count_granularity` marker is therefore PER-RESPONSE and CONDITIONAL:
`endpoint_exact` when every contributing bucket had timestamps (or none contributed), else
`hourly_bucket` when at least one legacy bucket fell back; the disclaimer wording is selected to
match. Per-window bucket counts
and the aggregate `occurrence_count` both SUM across all scanned sources: since issue #361 a
`LogOccurrenceBucket` record ID is source-aware — `(repository/signature/hour/width/source_id)` —
so distinct sources mint DISTINCT bucket IDs whose per-source counts each sum in, while a genuine
rescan of identical bytes mints the SAME bucket ID and is deduped (collapsed) before summing;
concatenating the identical `scan-logs` output therefore no longer double-counts buckets. All timestamp comparisons
(window derivation, classification, bucket cutoffs) are by parsed UTC instant, never raw RFC
3339 string order, because commit committer dates carry local offsets (`%cI`) while scan-logs
times are Z-normalized — a lexical comparison would misclassify across offsets. Since schema v3
(issue #362) every log record persists a retrievable `repository_id`, so `--repo` now FILTERS log
signatures (not just the code side): `RepositoryIndex::owner_of` resolves each signature's
attribution and a signature belonging to a different repository is soundly EXCLUDED — closing the
cross-repository false-regression lead the old disclosure could only warn about. A legacy `log:v2:`
record has an empty `repository_id` and cannot be proven in-repo, so it is conservatively EXCLUDED
under `--repo` (possible under-report, never a cross-repo bleed) and tallied. The former "logs are
never repository-filtered" `repo_scope_caveat` is GONE; a shrunken RESIDUAL `repo_scope_caveat`
(carrying `repo_scope`, `excluded_unattributed_signature_count`, and a fixed `message`) is emitted
ONLY when `--repo` is set AND at least one legacy unattributed signature was actually excluded — a
fully-v3 scoped store carries NO caveat. The old `distinct_repository_count`/`multi_repository_store`
disclosure fields are removed (attribution makes them unnecessary). Because `LogSource` is a non-identity input (a signature's
stable ID is `(repository_id, fingerprint_algorithm, template, severity)` only), a graph
combining multiple `scan-logs` outputs for one repo carries the same signature record ID more
than once; those records are grouped by stable ID and merged BEFORE classifying — earliest
`first_seen`, latest `last_seen` (by instant), distinct buckets summed across the group (deduped by
source-aware bucket record ID, per #361), aggregate `occurrence_count` summed — so exactly one row per signature ID is emitted, never
split across conflicting classes. Exit codes and the error
taxonomy mirror #118 exactly. Rows are regression LEADS, never proof this range caused the
failure; a ceased signature is not proof of a fix; occurrence data only reflects scanned log
sources. Cross-scan signature coalescing now works on BOTH read paths (#363 landed the
adapter-level retention): the embedded (`--data-dir`) lane loads through the log-retained read
surface (`read_all_records_log_retained`), which surfaces every distinct scan OBSERVATION —
each superseded non-temporal `ErrorSignature`/`LogOccurrenceBucket` version that
differing-content `scan-logs` ingests append, while an enrichment-only rewrite (evidence links
added by `resolve-frames`/`link-logs`, log payload unchanged) is retained as a single
observation and never double-counted (retraction boundary honored — a `forget`-retracted
observation re-observed by a LATER `scan-logs` is not resurrected; only the post-retraction
observation reaches the coalesced sum) — so `first_seen`/`last_seen`/occurrence counts are
reconstructed exactly as on the concatenated `--graph` JSONL. Since issue #361 made bucket identity
source-aware, per-window occurrence counts CONVERGE across `--graph` and `--data-dir` (distinct
sources sum on both, rescans collapse on both). When run over `--data-dir` with log records present,
the envelope still carries an `embedded_log_retention_caveat` disclosing the ONE residual divergence,
rooted purely in idempotent-write dedup of byte-identical non-temporal records (not a bucket-identity
gap): a byte-identical re-ingest of the whole `scan-logs` output is deduped to one physical record on
`--data-dir` but summed on `--graph`, so concatenating identical JSONL inflates the `--graph` aggregate
`occurrence_count` while an identical re-scan does not inflate `--data-dir`.
A single ingest is exact either way. Read-only, redaction-safe (no raw log text), deterministic and
byte-identical across runs. See `docs/cli/log-deltas.md`.

### `eg query error-context` (#324)

`eg query error-context <handle>` resolves ONE `ErrorSignature` and assembles a single
deterministic, trust-separated cross-domain envelope (issue #324) — one cited answer where an
agent otherwise runs four tools. It is a read-time JOIN that mints no edge and adds no node
kind, edge label, or trust class: the `query context` (#38) cross-domain bundle for the code
half (seeded from each resolved frame target via `record_context`), the #322
`FRAME_RESOLVES_TO` / #323 `EMITTED_DURING`+`REFERENCES_TASK` / #320 `AGGREGATES`+`CAPTURED_FROM`
log-edge topology for the runtime half, and the #118 `range_deltas` mechanics for the history
`first_seen_range`. Handle resolution has three precedence-ordered modes (the `log:v<N>:` prefix
is matched version-agnostically, so both legacy and current-schema handles resolve): exact
`log:v3:<hex>` record ID; a fingerprint/template-hash hex prefix (unique → resolve; ≥2 → `ambiguous` exit 1
with all candidate IDs; a bare hex prefix matching none falls through to symbol-name mode); and
an exact `Symbol` name whose frames resolved to it (a symbol named by MANY signatures returns
ALL of them, exit 0 — not ambiguity). A well-formed `log:v3:` handle that is not an
`ErrorSignature` (absent, or a `LogSource`/bucket ID) is `no_match` (exit 2), never silently
prefix-matched. Sections are trust-separated with a `trust_class` on every row: `signatures`
(`runtime_observation` — identity + `template_excerpt` + occurrence buckets + resolved frames),
`source_facts` (`source_fact`), `observations` (`agent_observation`, `EMITTED_DURING` runs
carrying their closed `correlation_basis` — `content_hash_join`/`temporal_correlation` — with
overlapping runs each kept, no silent winner), `project_state` (`REFERENCES_TASK` targets),
`artifacts`, `verification_evidence` (`EMITTED_DURING` `CommandRun`s carry their basis too), plus
`unresolved` and `excluded`. Runtime rows live ONLY in `signatures` — zero cross-class leakage
into `source_facts`. `first_seen_range` brackets the earliest signature `first_seen` in the
narrowest commit window (base = newest commit at/before it, head = oldest at/after, ties by
ascending SHA) and joins the reused `range_deltas` symbol groups against the frame targets into
`overlapping_symbol_deltas`; a plain `scan` graph reports `history_unavailable`, never a
fabricated window. `--at <commit>` re-resolves frames against that commit view; `--as-of
<instant>` bounds the occurrence-bucket view ENDPOINT-EXACTLY (issue #364): each bucket
contributes only its per-occurrence `occurrence_timestamps` at or before the cutoff (a
straddling schema-v3 bucket is sub-divided precisely, a zero-contribution bucket is dropped),
and a per-response `occurrence_count_granularity` marker reports `endpoint_exact` when every
listed bucket carried timestamps, else `hourly_bucket` when a legacy `log:v3:`-store bucket
(empty timestamps) fell back to the whole-hour predicate; the marker is emitted only under
`--as-of`. `--at`/`--as-of` are mutually exclusive → exit 1 `unsupported_combination`.
`--supersession exclude` (default) drops superseded/contradicted
agent rows into `excluded`; `include-but-flag` keeps and flags them. Since issue #362 (schema
v3) persisted `repository_id` on every log payload, `--repo` now SOUNDLY filters BOTH the code
side of the history join AND the runtime/log sections (signatures, frames, buckets, and their
`EMITTED_DURING` observations): a signature attributed to a different repository is excluded
via `RepositoryIndex::owner_of`, not merely disclosed. A legacy log record whose
`repository_id` deserializes empty cannot be proven in-repo and is conservatively EXCLUDED and
tallied under a shrunken residual `repo_scope_caveat` (reusing the `log-deltas`
`LogRepoScopeCaveat` shape), emitted ONLY when such a legacy signature was actually excluded —
a fully schema-v3 scoped store carries none.
`--protected-store <dir>` matches each signature's `LogSource` `source_artifact_hash` to a
`protected:v1:` handle at READ time (class + byte length only; raw bytes never read); the graph
must carry zero protected handles or the run exits 1 (`protected_handle_in_graph`). Over
`--data-dir` the current-state (no `--at`/`--as-of`) read loads through the log-retained surface
(#363), so multi-scan signature coalescing (earliest `first_seen`, latest `last_seen`, summed
occurrence, all buckets) is reconstructed exactly as on `--graph`; since issue #361 made bucket
identity source-aware, the occurrence-bucket block CONVERGES across `--graph` and `--data-dir`
(distinct sources sum on both, rescans collapse on both). The envelope carries an
`embedded_log_retention_caveat` disclosing the ONE residual divergence, rooted purely in
idempotent-write dedup of byte-identical non-temporal records (not a bucket-identity gap): a
byte-identical re-ingest of the whole output is deduped to one physical record on `--data-dir`
but summed on `--graph`. All
timestamp ordering is by parsed UTC instant, never raw RFC 3339 string order. Rows are
CORRELATION LEADS, never proof of cause: a resolved frame proves the backtrace NAMES a symbol,
an `EMITTED_DURING` edge is a correlation. Read-only, redaction-safe (only the bounded
`template_excerpt` escapes as free text), deterministic and byte-identical across runs.
See `docs/cli/error-context.md`.

### `eg query evidence-path` (#247)

`eg query evidence-path <source_id> <target_id>` traces ONE deterministic cross-domain
evidence witness path between two record handles (issue #247), answering "is record A
grounded in record B, and by what chain?" without hand-walking the graph. It is a read-time
traversal that mints no edge and adds no node kind, edge label, or trust class: the walk
runs over the graph's EVIDENCE/PROVENANCE edge subgraph only. Traversal membership is an
exhaustive compile-time partition of every `EdgeLabel` variant (a `match` with NO wildcard
arm, so a new variant fails to compile until classified — the completeness invariant):
TRAVERSED are the cross-domain grounding edges (`HAS_EVIDENCE`, `OBSERVES`, `VALIDATED_BY`,
`PRODUCED_EVIDENCE`, `FRAME_RESOLVES_TO`, `EMITTED_DURING`, `REFERENCES_TASK`,
`CLOSES_ACCEPTANCE_CRITERION`, `OWNED_BY_TASK`, and the rest of the evidence-link/log/project
registry); EXCLUDED are code-graph topology (`CALLS`, `CONTAINS`, `DEFINES`, `IMPORTS`,
`REFERENCES`, `IMPLEMENTS`, `MENTIONS`, `CHANGED_IN`, `PARENT_OF`, drift edges) and
intra-agent-memory scaffolding (`SESSION_OF`, `AUTHORED_BY`) — code-only CALLS/REFERENCES
call paths are the transitive-callers/callees lanes' job, not this one. Both sorted class
lists ride in the envelope so a `no_path` verdict is never presented as proof no grounding
exists. Reachability is UNDIRECTED (a grounding chain legitimately mixes edge directions, so
each edge is usable either way); each hop reports the edge's native `from`/`to` plus a
`traversal_direction` (`forward`/`reverse`). The path is the deterministic shortest path:
shortest hop count, then the lexicographically smallest path compared as the full ordered
sequence of `(neighbor_record_id, edge_record_id)` steps from the source (a difference at the
first step dominates any later step) — cycles terminate via a visited set. A stable edge ID
re-ingested with changed metadata over an append-only `--graph` resolves to its latest write
(mirroring embedded `latest_edge_versions`), so both transports surface identical edge
basis/confidence. Deleted records (tombstoned and
non-temporal) and edges touching a deleted endpoint are excluded — a current-state view, no
`--at`/`--as-of`. Over a `scan-history` store this lane now defaults to the HEAD-anchored corpus
(records/edges current at each repository's stamped HEAD; a witness edge removed before HEAD is
excluded, so a path present only at an earlier commit yields `no_path`); `--all-history` opts into
the union of all commit snapshots (the pre-#456 default) and `--at-head` forces head — mutually
exclusive with each other (exit 1 `unsupported_combination`), disclosed via
`corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (issue #456; see `docs/cli/corpus-modes.md`).
Endpoint/exit taxonomy: a witness path (>=1 hop) exits 0; `source_id ==
target_id` is `identical_endpoints` (exit 1); two live but disconnected endpoints yield a
machine-readable `no_path` verdict (exit 1, never a silent empty list); an absent endpoint is
`endpoint_not_found` and a tombstoned endpoint is `endpoint_tombstoned` (both exit 2,
DISTINCT labels; the source's problem is reported first when both are bad). An `EMITTED_DURING`
hop carries its `basis` (`content_hash_join`/`temporal_correlation`) and documented
`confidence` (`1.0`/`0.5`) — a correlation lead, never causation. The lane is repo-agnostic
(endpoints are exact IDs; a chain may cross repositories), so there is no `--repo` flag.
Read-only (the `--data-dir` path reads a throwaway copy), redaction-safe (only IDs, domains,
kinds, edge labels, paths, spans, counts, and basis strings escape — never raw
source/transcript/command/patch text), deterministic and byte-identical across runs. A witness
path proves a live evidence-edge chain connects two records; it is NOT proof the cited code
still matches current source. See `docs/cli/evidence-path.md`.

Transport parity (#550): the walk reads edges, so every ingest stores each inline evidence
link's `OBSERVES`/`VALIDATED_BY`/… edge, not only the daemon. An observation written with
`eg write observation --out` and `eg ingest` (embedded, dry-run, chunked) stores the same
graph as the same observation recorded through MCP `record_observation`, and
`evidence-path` answers `ok` on both. See "Inline evidence links become traversal edges" in
`docs/cli/ingest.md`.

### `eg query file` (#158)

`eg query file <path> --at <commit>` / `--as-of <instant>` reconstructs the deterministic
set of symbols a file defined at a chosen commit or valid-time instant (issue #158) from a
`scan-history` graph or embedded store. A symbol tombstoned at or before the point never
appears; spans and names are the recorded state as-of the point, not the current tree. Each
row carries a stable record ID plus a repo-relative file/span handle, and the envelope
records the resolved commit/instant. A file that existed but defined zero symbols is an
explicit `empty_symbol_set` success (exit 0); an unknown path or a path absent at the point
is a machine-readable error (exit 2); `--tx-as-of` on `query file` is reserved and returns
`not_implemented` (exit 1). Code-facts only, read-only, and byte-identical across runs.
Without `--at`/`--as-of` over a `scan-history` corpus the lane is HEAD-anchored by default
(issue #519): one row per symbol, its latest version, with `corpus_mode` disclosed;
`--all-history` restores every per-commit version and `--at-head` makes the default explicit.
See the `eg query file` section of `docs/cli/query.md`.

### `eg query coupling` (#153)

`eg query coupling <path>` ranks the files that historically changed in the same commits as
a target file over a `scan-history` store, using the distinct-commit co-change count and a
documented normalized strength (`jaccard_v1`: shared commits over the union of both files'
change sets) plus a directional confidence (shared commits over the target's changes), so
high-churn files cannot dominate purely by volume. A minimum-support threshold
(`--min-support`, default 2, max 100) suppresses noise pairs and is echoed in the answer;
`--limit` (default 20, max 500) caps rows with an explicit truncation signal. Temporal scope
follows the existing selector contract: full history, `--base`+`--head` range, `--at`, or
`--as-of`. Both target and partners must resolve to `File` nodes, so untracked, ignored, and
non-source paths never appear. Rows are historical co-change leads — never proof of
dependency, and absence of coupling is not proof of independence. Output is deterministic
and byte-identical across runs. See `docs/cli/coupling.md`.

### Deleted symbols stay searchable (`eg query symbol`)

`eg query symbol <name>` keeps DELETED code searchable: a symbol the current
code no longer has comes back as its own row after any live rows, marked
`"status": "deleted"` with a `deletion` object — `basis: commit`
(`deleted_in_commit` + `deleted_at`, from the lifeline change detection),
`basis: refresh` (`eg refresh` retired it from the scanned working tree; cites
`tombstone_record_id` + `scanned_head_commit`, and claims neither a time nor
whether the removal is committed, since tombstones carry no clock; a
removal that a refresh's history catch-up replayed answers `commit`, as a
fresh `eg init` would), or
`basis: absent_at_head` (no removing commit that leads to HEAD on record; a
removal on another branch, or before a gap in the history, does not count,
#838). The row shows the symbol's last recorded version, one on the line of
HEAD first; live rows are unchanged. This also fixes `eg
init` stores, where a refresh-deleted symbol used to answer as LIVE from the
HEAD commit snapshot (tombstones never suppress history versions): the HEAD
anchor now treats a code tombstone written after a symbol's last version as
retiring it, so `deps`/`path`/`context` see it as absent while `--at`/`--as-of`
are unchanged. Embedded stores drop tombstoned nodes from the serving read, so
the lane reads them back via `EmbeddedAletheiaSink::read_retired_code_nodes`
(`codegraph:` only; evicted records never surface), from the same private
store snapshot as the records: one store copy and one engine open per answer
(Ledger, `docs/perf/query-symbol-baselines.md`). `eg query lifeline` now
finds a refresh-retired symbol too. See the "Deleted symbols stay searchable"
section of `docs/cli/query.md`.

### The explorer over a history store (#796)

`browse_nodes` and `node_neighbors` show the version at `HEAD` of each node.
Code that `HEAD` no longer has keeps its row, with its last version,
`status: "deleted"` and `blast_radius: false`. An edge of the code that `HEAD`
no longer has, such as a removed call, is there too, after the live edges, with
`status: "deleted"`. `total`, `kinds`, `domains`, `counts` and `labels` include
deleted rows, and `deleted_counts` says how many edges of a node are deleted.
Commits, changes and every record outside the code graph are always `live`, and
so are the edges to them. The head cut is the one of the other lanes
(`current_view`, `head_anchored_view`). It runs over the nodes that an answer
shows, so the count over the whole store still decodes no record. Where two
repositories share a commit, each node follows the `HEAD` of its own. A test
compares the rows and edges with a plain scan of `HEAD`.

### Daemon reads of a history store (#638)

The daemon answers unpinned verbs from the head view of a `scan-history` store
and never rebuilds every commit (ADR 0020). A plain `symbol_by_name` returns
what `eg query symbol` returns: one row per live symbol at HEAD, then deleted
symbols as `status: "deleted"` rows with the same `deletion` object.
`params.all_history: true` returns one row per commit (the behavior before
#638); it is refused with `as_of`. `file_defines` lists the file at HEAD (it
answered nothing over a history store before), `observations_for_symbol` and
`clone_classes` (and `eg query clones`, which used to count deleted bodies as
live copies) read the HEAD-anchored corpus, and `corpus_mode` is disclosed on
`symbol_by_name` and `file_defines`. Verbs pinned to a commit or instant answer
as before. `eg query symbol --daemon --format text` prints the deletion lines of
the local lane. Tests: `tests/integration/daemon_history_reads.rs`.

`eg query symbol` and `eg query file` with `--daemon` pass `--all-history` on
and refuse contradicting corpus flags with `unsupported_combination`, as without
`--daemon` (#712; they used to drop the flags and answer at HEAD). For this,
`file_defines` takes `params.all_history` too. Unpinned rows carry the local
lane's `corpus_*` fields. Both verbs report `page.total_matches` and
`page.applied_limit`, and an answer that the daemon's row limit cut says so
(`result_complete: false` per row, `daemon_row_limit` on stderr). See
`docs/cli/corpus-modes.md`.

### `eg query symbols` HEAD-anchors and marks deleted matches (#585)

`eg query symbols <PATTERN>` used to list every commit version of every
matching symbol over a `scan-history` store, deleted ones as if live, so the
first row could cite a stale span. It now follows `eg query symbol`: HEAD-anchored
by default (one HEAD row per live symbol), each removed match once after the live
rows as a `status: "deleted"` row with the same `deletion` object, `--all-history`
for the every-version union, `--at-head` to make the default explicit, and
`corpus_mode` disclosed on every row. Identical on `--graph` and `--data-dir`.
See `docs/cli/query.md` § `eg query symbols`.

### Task answers HEAD-anchor the code they cite (#767)

`eg query task`, the daemon verb `criteria_for_task` and the MCP tool
`task_evidence` used to list every stored commit version of a cited record in
`source_facts` (one function gave 11 rows over 11 commits), and deleted code as
if live. They now list each cited record once at HEAD, then each one that the
current code no longer has as a `status: "deleted"` row with the `deletion`
object of `eg query symbol`, for files, modules and imports too. A link to code
that `eg refresh` retired is such a row and no longer an `unresolved` link over
`--data-dir` and in `criteria_for_task`; `task_evidence` reads a part of the
store without the retired nodes, so there it stays `unresolved`. `eg query task`
gains `--at-head` / `--all-history` (`params.all_history` on the verb), reads
the head view by default, and discloses its corpus. The rows come from
`query::task_code_facts` on every transport. A `criteria_for_task` call with
`as_of.valid_time` still lists every version up to that instant, and reports no
`corpus_mode`. Tests: `tests/integration/task_corpus.rs`. See
`docs/cli/task-queries.md`.

### `eg query lifeline` (#96, #215)

`eg query lifeline <symbol>` returns one symbol's chronologically ordered lifecycle events
(`introduced`, `modified`, `removed`, `reintroduced`) from a `scan-history` graph or embedded
store, keyed on the stable symbol-identity contract (ADR-0004) so same-name symbols never
bleed into the answer. Each event carries the commit SHA, its valid time, a stable record ID,
a repo-relative file/span handle (or documented absent-span reason), and the `SemanticDrift`
record ID + score for a modifying step when a drift record exists (drift-absent otherwise,
never a fabricated 0). Output is newline-delimited JSON by default — one event per line,
byte-identical across runs; `--format text` prints a human-readable timeline. Unknown symbols
and symbols with no commit-linked history exit 2; ambiguous names list all candidate record
IDs and exit 6. Events are advisory temporal facts, never a risk or behavior claim.
Merges are judged per parent both ways: a merge that keeps a symbol a side branch removed
(`git merge -s ours`) is `reintroduced`, so a symbol live at HEAD never ends on `removed`.
See `docs/cli/lifeline.md`.

### `eg query public-api` (#213)

`eg query public-api` enumerates the externally-reachable public API surface of the Rust
library at the repository root and of every workspace member with a `src/lib.rs` (#737), from recorded per-symbol visibility (issue #124) and module containment — never a
`pub` token grep. `pub` items trapped in non-`pub` modules are excluded; `pub use` re-exports
are included and attributed to the re-export site; `pub(crate)`/`pub(super)`/`pub(in path)`
items are crate-internal and tallied, not listed. Every row carries a stable record ID plus a
repo-relative file/span handle. An empty surface is an explicit machine-readable success
(exit 0 with an `empty_surface` diagnostic), not an error. Output is deterministic and
byte-identical across runs. Parse-derived, never a build-verified or semver claim.
See `docs/cli/public-api.md`.

### `eg query unsafe-sites` (#222)

`eg query unsafe-sites` inventories the scanned repo's own `unsafe`-code surface detected
over the Tree-sitter AST (never the word `unsafe` in comments, strings, doc comments, or
identifiers). Each row carries a closed site kind (`block` / `fn` / `impl`), the stable record
ID, the repo-relative file/span handle, and the enclosing symbol handle (explicit `null` when
top-level); the envelope reports an aggregate count equal to the number of returned sites.
Rows are an advisory inventory from deterministic extractor facts, never a soundness verdict —
a zero count is not a safety guarantee (macro-generated, build-script, and dependency `unsafe`
are out of this slice). Accepts `--path` (subsystem prefix), `--repo`, and `--at <commit>`
(valid-time pin). An empty scope reports `no_sites_in_scope`; an out-of-store scope is
`scope_not_found` (exit 2). The kind set is closed for this slice. Over a `scan-history` store
this lane now defaults to the HEAD-anchored corpus (sites current at each repository's stamped
HEAD; a site removed before HEAD is excluded); `--all-history` opts into the union of all commit
snapshots (the pre-#456 default) and `--at-head` forces head — mutually exclusive with each other
and with `--at` (exit 1 `unsupported_combination`), disclosed via
`corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (issue #456; see `docs/cli/corpus-modes.md`).
See `docs/cli/unsafe-sites.md`.

### `eg query at` (#151)

`eg query at <path>:<line>` resolves a raw location (compiler diagnostic, backtrace frame,
diff hunk, `git blame -L` output) to the smallest enclosing `Symbol` node whose recorded span
contains that line, plus the enclosing chain of containing modules and symbols ordered
outermost → innermost. Pure span-containment over already-stored data — no daemon, no
embeddings. A line outside every symbol span is a typed `no_enclosing_symbol` answer (exit 2),
never a nearest-neighbor guess; malformed locations exit 1 (`malformed_location`). The `--at
<commit>` temporal pin resolves spans as they existed at that commit. Output is a
deterministic JSON envelope, byte-identical across runs. See `docs/cli/query.md`.

### `eg query locate` (#212)

`eg query locate <path>:<line>` is the positional sibling of `query at` and positional entry
into the `eg query context` contract (issue #212): it resolves the innermost enclosing `Symbol`
(reusing the #151 span-containment resolver, same innermost-of-nested selection and enclosing
chain) and returns that symbol's same trust-separated cross-domain bundle as `query context` —
`source_facts`, `observations`, `project_state`, `artifacts`, `verification_evidence`, and
`unresolved` — anchored on the located record ID so same-name symbols never bleed in. Absence is
always typed, never a guess: a line in a gap is `no_enclosing_symbol` (exit 2), a line beyond the
file's last recorded structural span is `line_out_of_range` (exit 2, carrying `max_known_line` —
`File` nodes store no line count, so the recorded extent is the deterministic upper bound), and
an unknown path is `no_match` (exit 2). Both `--at <commit>` and `--as-of <instant>` temporal
pins select which symbol is located (the bundle itself is not temporally filtered, matching
`query context`); an unscoped cross-repository path collision fails closed (`ambiguous_repository`,
exit 1). Read-only over `--graph`/`--data-dir`; output (JSON or `--format text`) is deterministic
and byte-identical across runs. See `docs/cli/query.md`.

## Validation, schema constraints, sidecar index

### `eg validate` (#103)

Pre-ingest referential-integrity validation (issue #103):

```powershell
# Gate a graph JSONL between scan and ingest
cargo run -- validate graph.jsonl                 # exit 0 clean, 1 defects, 2 load error
cargo run -- validate graph.jsonl --format text   # human-readable one-line-per-defect form
```

`eg validate` runs one read-only, offline pass asserting a graph JSONL (from `scan` or
`scan-history`) is referentially closed: every edge endpoint resolves to a present node,
every `DEFINES`/`CONTAINS`/`CALLS`/`IMPORTS`/`MENTIONS` edge targets an allowed node kind,
no tombstoned-and-unsuperseded record is still referenced by a live edge, and no topology
node is orphaned. Zero defects exit 0; any defect exits 1 with one machine-readable JSONL
diagnostic per defect in deterministic canonical order (byte-identical across runs). Output
is redaction-safe — record IDs, categories, relation labels, paths, spans, and counts only.
Structural reference closure only: never parse correctness, semantic accuracy, schema-version
compatibility, or extraction completeness. See `docs/cli/validate.md`.

### `eg audit schema-constraints` (#486)

`eg audit schema-constraints --data-dir <dir>` evaluates — and optionally declares —
`AletheiaDB` 0.2.0's opt-in per-label schema constraints as a COMMIT-TIME BACKSTOP for the
schema contract (issue #486). `eg validate` gates a JSONL file BETWEEN scan and ingest, so it
cannot see a bad write reaching a store by another path (hand-edited store, foreign writer,
adapter regression); a declared constraint is enforced at the pre-apply commit hook, aborting
the whole transaction with zero partial application. PHASE 1 FINDING (the question that decided
the issue): the store-side label partition is NOT too coarse — `node_label(kind) ==
kind.as_str()` for every `NodeKind`, so it is ONE LABEL PER KIND (`Symbol` and `Task` never
collide), plus the literal `Tombstone` label, plus one edge type per `EdgeLabel`. The inventory
is DERIVED from new `NodeKind::ALL` / `EdgeLabel::ALL` constants, each pinned against an
INDEPENDENT oracle — `serde`'s unknown-variant error, regenerated by the derive macro from the
enum definition — plus a write-site test that `node_label(kind) == kind.as_str()` for every
kind, so it can never silently drift from the adapter (a guard that merely iterated `ALL` would
be circular and could not fail). The declarable keys are
exactly the ones `base_properties` writes unconditionally: `codegraph_id`/`record_type`/
`summary` (String) + `schema_version` (Int), and on edges `label`/`source_codegraph_id`/
`target_codegraph_id`/`egregore_seq` — the last being a write-sequence NUMBER stored as a
STRING, so declaring it `Integer` would break every edge write (a concrete trap the audit
surfaces, pinned by test). Two profiles: `spine` (default; identity + routing only) and
`full-base` (adds `summary`/`egregore_seq`). NO profile declares a per-kind PAYLOAD field, by
construction and by test — that is the class a future slice is free to drop, and a constraint
firing on a legitimate future write is worse than no constraint. SCHEMA-BUMP ANSWER: a
per-domain `SCHEMA_VERSION` bump changes the VALUE not the TYPE (`Integer` stays valid), and a
new `NodeKind` mints a NEW label which carries no declaration and is fully schemaless — so both
bump directions are safe; only renaming/removing a `base_properties` key is breaking, recorded
as a hard prerequisite in `docs/schema/schema-versioning.md` §10 (drop first). The DEFAULT
action is a strictly read-only report (throwaway store copy, no write lease, upstream
`.dry_run()`, which declares nothing); `--declare` is opt-in Phase 2 and takes the write lease;
`--drop` retracts — scoped by default to Egregore's OWN labels (a foreign tool's declaration is
retained and reported, `--include-foreign` widens) and recording a `dropped_constraints`
before-image, since upstream rewrites the sidecar atomically and you cannot re-declare what you
can no longer enumerate. That before-image carries the COMPLETE property descriptor
(`property`/`declared_type`/`vector_dim`/`required`/`nullable`), not just the key names: for an
Egregore-owned label the names would suffice (re-running `--declare <profile>` regenerates type
and optionality), but `--include-foreign` retracts declarations `--declare` can NEVER rebuild, so
a name-only record would leave the "recoverable" claim false in exactly the case the before-image
exists for. `vector_dim` rides separately because upstream's type token collapses every vector arm
to `vector`, and a restored constraint missing it silently widens to accept any dimension.
Declaration is NOT atomic across labels, so a mid-run refusal prints
the FULL report with `declared_labels` + `declaration_refusal` naming exactly what landed. Nothing in Egregore's write path declares
constraints automatically. Only labels the store HOLDS are scanned (one `db.schema()` call
finds them); every absent label is reported `not_present`, never a vacuous `conforms`, and a label the store holds that Egregore CANNOT
write is reported under `observed.unknown_*` and NEVER scanned (the disclaimer says so, so a
passing verdict never implies it covered them). `checked` counts store ENTITIES: the adapter is
append-only, so an Egregore-superseded record version is a distinct live engine entity and IS
scanned — the count tracks `eg inspect --data-dir` physical totals, it does not dedupe.
Violations cite offending records by `codegraph_id`, resolved from upstream's engine-internal
`u64` sample ids; an unresolvable sample is COUNTED, never emitted, and citations are published
ONLY when the engine's sample is provably complete (upstream keeps just its first 16 offenders
per group in randomly-seeded map order, so a larger group's subset varies per process —
`sample_complete: false` then omits the ids rather than break byte-identical output). Every
store-read value (record handles, foreign labels, sidecar declarations) is control-sanitized
via the #104 helper before rendering — handles are never truncated, since a truncated handle
stops being a citation. Output is allow-list only
(labels, property keys, type tokens, counts, upstream reason strings, record handles — never
payload text, never an engine id) and byte-identical across runs. Exit 0 clean, 1 non-conforming or declaration refused (full report still printed either way),
2 usage/load — a read or scan failure is exit 2 with a stable stderr `code`, never exit 1, so a
CI gate is never told "violations found" for an I/O error. Conformance is a STRUCTURAL
check of property presence and type only — never proof that content is correct, that a schema
version is semantically compatible, or that extraction was complete; and because upstream
quarantines a corrupt constraint sidecar rather than bricking startup, a declared constraint is
a BACKSTOP THAT CATCHES MISTAKES, never a proof obligation the rest of the system may lean on.
See `docs/cli/schema-constraints.md`.

### `eg index` sidecar index (#447, #120)

`eg index <graph>` builds a persistent sidecar index at `<graph>.idx` (issue
#447) so targeted `eg query … --graph` lanes seek to the records they need
instead of deserializing the whole file. The index is content-addressed on the
graph's BLAKE3 + byte length: a stale, corrupt, missing, or version-mismatched
index is silently ignored and the lane transparently cold-scans, so results are
BYTE-IDENTICAL with or without the index (a pure access-path optimization).
Format v2 (issue #120) is a set of binary tables a query reads in place by
binary search, with a cheap validity check (length, modification time, sampled
blocks; the full BLAKE3 only when the time differs), so a lookup's index cost
does not grow with the graph. `eg query drift` (unscoped) also uses it, and
`eg audit query-budget` builds the index for its stores in setup and now gates
at 10x records ≤ 2x latency (measured 0.95x).
The producer commands write it: `eg scan`, `eg scan-history`, and `eg ingest`
build `<graph>.idx` automatically after writing/validating the graph (opt out
with `--no-index`; a failed auto-build prints a one-line stderr warning and never
fails the scan/ingest), and `eg index` rebuilds it explicitly (atomic temporary file
+ rename, deterministic bytes) and refuses (exit 2) any graph a cold load would
reject. A query path never writes it; `eg init`/`eg refresh` build none. Migrated lanes (`deps`, `context`/`symbol`, `at`/`locate`, `file`,
`who-imports`, `transitive-callers`, `transitive-callees`, `tests`, `change-impact`) take the fast path only for the plain current-state, unscoped
invocation; `--repo`/`--at`/`--as-of`/`--repo-path` and every other `--graph`
lane stay on the cold full-file scan. Composing with #457 (which made
`deps`/`who-imports` HEAD-anchor by default over a history store), the index
header carries a `has_temporal_history` flag set when the graph
is a `scan-history`/corpus store (any temporal record or `Commit` node); the
loader then falls back to the cold whole-file scan for the migrated lanes over
such a store — the #457 HEAD-anchor gate needs global commit topology and every
record version a targeted closure cannot supply — so the answer stays
byte-identical, while a plain current-tree `scan` graph keeps the fast path.
Issue #538: every indexed load also hydrates every `Repository` node (corpus-mode
detection reads their `source_snapshot`, so `who-imports`' `Import` closure no
longer discloses `single_snapshot` over a snapshot-bearing graph), and `query
symbol` also hydrates each matched symbol's file as a `ByPath` closure (its
`extraction_completeness` reads the `Diagnostic` markers on that file, which
have no edge to the symbol), so the read grows with the matched files, not the
graph.
See `docs/cli/index.md`.

## More query lanes

### `eg query public-api-deltas` (#157)

`eg query public-api-deltas <base> <head>` classifies changes to the externally-reachable
public API surface between two commit handles from a `scan-history` graph or embedded store,
composing the issue #118 range mechanics with the issue #124 visibility/signature capture.
Exported-symbol changes land in a closed change-class set (`added`, `removed`,
`signature_changed`, `visibility_narrowed`, `visibility_widened`); removal, signature change,
and narrowing carry `potentially_breaking: true` — a review flag, never a semver or breakage
claim. Non-exported symbol deltas never appear as public-API changes; they are tallied and
listed only with `--include-internal` in a group labeled `internal_not_public_surface`.
`--callers` joins base-endpoint caller leads onto removed/signature-changed rows. Rows carry
stable record IDs, file/span handles (base-side tombstone handles for removals), the
introducing commit with valid time, and before/after visibility/signature surface text.
Output (JSON or `--format text`) is deterministic and byte-identical across runs.
See `docs/cli/public-api-deltas.md`.

## Retraction and eviction

### `eg forget` (#231)

Record retraction (issue #231):

```powershell
# Retract one persisted agent-authored or sensitive record by stable handle
cargo run -- forget agent_memory:v1:<hex> --data-dir .egregore --reason "leaked customer name"   # exit 0
cargo run -- forget agent_memory:v1:<hex> --data-dir .egregore --reason "anything"               # exit 0 (already_retracted no-op)
cargo run -- forget codegraph:v5:<hex> --data-dir .egregore --reason "wrong"    # exit 1 (deterministic_code_fact)
cargo run -- forget agent_memory:v1:missing --data-dir .egregore --reason "x"   # exit 2 (not_found)
```

`eg forget` logically retracts one record from every transaction-time-current read surface
(structural, semantic/vector, context, task, memory, audit, failures, changes, inspect, the
MCP tools, and the daemon's record lookups — direct `GET /v1/records/{id}` and the bulk
`GET /v1/records` serving view) by writing a citable `Retraction` event —
actor, transaction time, redacted reason, prior record handle — plus a tombstone in the
target's domain, through the ordinary
adapter boundary. Deterministic code-graph facts are refused with a machine-readable error
naming `eg refresh`/re-scan; derived semantic measurements (`SemanticDrift` and its edges)
are refused the same way naming re-scan/re-ingest, as is any other commit-anchored temporal
node (`temporal_record`) a tombstone could never suppress; tombstones and retraction events
are also refused. Citing
records survive with their link reported as a `stale_evidence_target` diagnostic, historical
transaction-time views predating the retraction still see the record (bi-temporal honesty),
and re-running on an already-retracted handle is a no-op success returning the original
event. With a pinned `--transaction-time` the envelope is deterministic and byte-identical
across runs. See `docs/cli/forget.md`.

### `eg forget-repo` (#248)

Whole-repository logical eviction (issue #248):

```powershell
# Dry-run (DEFAULT): read-only plan, mutates nothing, takes no write lease
cargo run -- forget-repo acme/widget --data-dir .egregore --reason "offboarded customer"   # action: dry_run
# Perform the eviction (one event + one tombstone per attributed record)
cargo run -- forget-repo acme/widget --data-dir .egregore --reason "offboarded" --confirm   # action: evicted
cargo run -- forget-repo acme/widget --data-dir .egregore --reason "x" --confirm            # action: already_evicted (idempotent)
cargo run -- forget-repo no-such-repo --data-dir .egregore --reason "x"                      # exit 2 (unknown_repository_selector)
```

`eg forget-repo <selector>` logically evicts EVERY record of ONE repository from a shared
multi-repo embedded store across all domains, leaving co-resident repositories byte-identical
— the SANCTIONED BULK EXCEPTION to #231 (the unit is the whole repository, not one fact).
Dry-run is the default (strictly read-only, no write lease, reads a throwaway snapshot copy);
`--confirm` opens the leased store (inherits `store_contended`) and writes exactly ONE eviction
event (a reused `NodeKind::Retraction`, agent-memory domain, NO schema bump, prior handle = the
repository id, deterministic id in a namespace distinct from #231) plus one domain-scoped
tombstone per attributed record. Attribution SEEDS from `RepositoryIndex` (code containment,
`SemanticDrift`, log `repository_id` #362) then EXTENDS by an undirected walk over the
cross-domain evidence subgraph (exhaustive `EdgeLabel` match, no wildcard — the #247 completeness
invariant), except that an agent-authored (`agent_memory`) source never hands its repository on to
the record it names (only to its own `PRODUCED_PATCH` / `PRODUCED_EVIDENCE` output), so one agent's
link cannot make an eviction tombstone another agent's records or an unowned task: a record reached from exactly one repo is attributed; reached from ≥2 is SHARED and
NEVER evicted (`shared_cross_repo`); with no derivable attribution it is REPORTED under
`unattributable` and NEVER evicted (legacy `log:v2:` empty `repository_id`, orphan artifact); a
SURVIVING record citing an evicted handle is KEPT with its dangling link reported under
`cross_repo_citations`. The repository IDENTITY node is ALSO tombstoned (catalog-clean eviction),
so an evicted repo drops off the catalog: a scoped `eg query symbol <name> --repo <evicted>` now
exits 1 (`unknown_repository_selector`, the selector is genuinely gone), not an in-repo no-match —
prove zero leakage via an unscoped lane. Idempotency keys on the surviving eviction EVENT (resolves
against the history view with eviction tombstones stripped), so a second `--confirm` is
`already_evicted` despite the tombstoned identity. Eviction is logical and bi-temporally honest
(bytes stay for `--at` history); selector resolution reuses `resolve_selector` (unknown/ambiguous →
exit 2, candidates listed). Deterministic and byte-identical under a pinned `--transaction-time`.
Residual: on a `scan-history` store, commit-anchored temporal code snapshots are re-emitted by the
current-state read regardless of tombstones (the same wall #231's `--at` honesty relies on), so
they are a DOCUMENTED residual gap disclosed in the report's `temporal_snapshots_retained` section
(present in dry-run and `--confirm`), not silently suppressed; follow-up #472 tracks the full fix.
#472 then suppressed active eviction targets (snapshots included) from `symbol`/`symbols`/`context`/
`deps`/`transitive-callers`/`inspect`, and #561 extended that to the union-corpus lanes
(`subsystem --all-history`, `complexity`, `near-clones --all-history`, `file --all-history`) via
`repo_evict::without_evicted_records`. The shared store read (`read_store_records` in
`src/cli/records.rs`) now drops them for every command, so `ownership`, `diagram`,
`belief-timeline`, the other `--all-history` lanes, `bundle export` and `export scip` hold the
eviction too. The snapshots stay readable only by a query that names a commit: `--at`, `--as-of`
or a commit range.
See `docs/cli/forget-repo.md`.

## Inventory and triage lanes

### `eg query undocumented` (#257)

`eg query undocumented` lists externally-reachable public symbols whose captured doc-comment
fact (issue #124) is absent, by joining the issue #213 public surface with the recorded doc
facts — never a `pub` grep and never a rustdoc build. Any doc form (`///`, `/** */`,
`#[doc = "..."]`) excludes a symbol; a plain `//` comment does not. Each row carries a stable
record ID, a repo-relative file/span handle, and the concrete evidence asserted
(`externally_reachable`, `doc_comment_absent`). Re-export rows are attributed to the `pub use`
site with the checked target cited; a doc comment at either the re-export site or the target
counts as documentation. `--include-private` widens to a whole-crate doc audit;
`--limit` truncates deterministically with a diagnostic. The lane asserts doc presence/absence
only — never doc quality — and a pre-#124 store yields an explicit `doc_facts_unavailable`
capability verdict instead of treating every symbol as undocumented. Zero undocumented symbols
is an explicit success (exit 0, `no_undocumented_items` diagnostic; when unresolved re-exports
or missing doc capture leave blind spots, `empty_result_with_blind_spots` instead — never a
certified-clean claim). Output is deterministic and byte-identical across runs.
See `docs/cli/undocumented.md`.

### `eg query ownership` (#245)

`eg query ownership [path]` aggregates the issue #116 author-attributed history into a
per-file ownership and bus-factor map: for every indexed source file present at the resolved
anchor commit (repository head, `--at <sha>`, or `--as-of <rfc3339>`), a ranked author list
with distinct in-scope commit counts and ownership shares, a primary owner (max share; ties
break to the lexicographically smallest `(author_email, author_name)` identity), and the bus
factor — the minimum number of top authors whose cumulative share reaches `--threshold`
percent (default 50, integer arithmetic). Rows carry the `File` node's stable record ID and
are ordered most-concentrated-first; `--limit` (default 100, max 1000) truncates with an
explicit `truncated` signal. Rows are empirical history-derived leads, never declared
ownership, review authority, or expertise; CODEOWNERS is never consulted. `author_email` is
redaction-eligible PII per `docs/schema/redaction.md`: raw at rest in a local store, a stable
`<REDACTED:email:hash_prefix>` marker in redaction-on exports. Unknown paths, missing/ambiguous
commits, malformed timestamps, and out-of-range threshold/limit fail with stable
machine-readable diagnostics (deltas-style exit codes); output is deterministic and
byte-identical across runs. See `docs/cli/ownership.md`.

### `eg query unwrap-expect`

`eg query unwrap-expect` inventories `.unwrap()` / `.expect()` panic-risk method-call sites
detected over the Tree-sitter AST (never text in comments, strings, or doc comments). Each row
carries a closed category (`unwrap` / `expect`), a `production` vs `test` context, the stable
record ID, the repo-relative file/span handle, and the enclosing symbol handle (explicit `null`
when top-level). Rows are advisory triage leads from deterministic extractor facts, never
verdicts. Accepts `--path` (subsystem prefix), `--repo`, and `--at <commit>` (valid-time pin).
An empty scope reports `no_sites_in_scope`; an out-of-store scope is `scope_not_found` (exit 2).
The method set is closed for this slice. Over a `scan-history` store this lane now defaults to the
HEAD-anchored corpus (sites current at each repository's stamped HEAD; a site removed before HEAD
is excluded); `--all-history` opts into the union of all commit snapshots (the pre-#456 default)
and `--at-head` forces head — mutually exclusive with each other and with `--at` (exit 1
`unsupported_combination`), disclosed via `corpus_mode`/`corpus_mode_source`/`corpus_disclaimer`
(issue #456; see `docs/cli/corpus-modes.md`). See `docs/cli/unwrap-expect.md`.

### `eg query debt-markers` (#218)

`eg query debt-markers` inventories human-authored `TODO` / `FIXME` / `HACK` / `XXX`
debt-comment markers detected inside Tree-sitter comment nodes (never text in string or
character literals, never identifier substrings). Each row carries a closed lowercase
category, the trimmed single-line note text, the stable record ID, the repo-relative
file/span handle, and the enclosing symbol handle (explicit `null` at module top level).
Rows are advisory triage leads from deterministic extractor facts, never verdicts. Accepts
`--path` (subsystem prefix), `--repo`, and `--at <commit>` (valid-time pin). An empty scope
reports `no_markers_in_scope`; an out-of-store scope is `scope_not_found` (exit 2). The
marker set is closed for this slice. Over a `scan-history` store this lane now defaults to the
HEAD-anchored corpus (markers current at each repository's stamped HEAD; a marker removed before
HEAD is excluded); `--all-history` opts into the union of all commit snapshots (the pre-#456
default) and `--at-head` forces head — mutually exclusive with each other and with `--at` (exit 1
`unsupported_combination`), disclosed via `corpus_mode`/`corpus_mode_source`/`corpus_disclaimer`
(issue #456; see `docs/cli/corpus-modes.md`). See `docs/cli/debt-markers.md`.

### `eg query unreferenced` (#113)

`eg query unreferenced` lists code symbols with zero recorded inbound reference edges
(`CALLS`/`IMPORTS`/`MENTIONS`, plus the extractor's `REFERENCES` and `IMPLEMENTS` usage
edges) as prune-triage candidates. The structural `DEFINES`/`CONTAINS` edge from a symbol's
own file or module never counts. Rows are leads, never proof of dead code — public API
consumed elsewhere, trait dispatch, macro-generated call sites, FFI, derives, and entry
points are documented false-positive classes. Candidates in `Diagnostic`-marked file scopes
carry an advisory extraction-completeness caveat (issue #87). Tombstoned symbols are
excluded; an empty candidate set is an explicit success (exit 0 with a `no_candidates`
diagnostic, distinct from `no_symbols`). Output is deterministic, byte-identical across
runs, and sorted by path, start line, then record ID. See `docs/cli/unreferenced.md`.

### `eg query manifest-deps` (#180)

`eg query manifest-deps` lists every directly-declared Cargo dependency captured at scan time from
`[dependencies]`, `[dev-dependencies]`, and `[build-dependencies]` as citable
`DependencyDeclaration` facts: crate name (plus the `declared_as` manifest key for
`package = "…"` rename pairs, which are never collapsed), kind (`normal`/`dev`/`build`), the
declared version requirement as written, the resolved version from the nearest `Cargo.lock`
(a parseable declared requirement gates every path, including a stale sole locked version;
markers `locked` / `no_lockfile` / `not_in_lockfile` / `ambiguous_in_lockfile` /
`requirement_unsatisfied_in_lockfile` / `lockfile_unreadable` — never a guessed version, and
never a fallback past an invalid nearest lockfile), the
declaring package, and the repo-relative manifest handle. `--name <crate>` answers the direct
"do we depend on X?" lookup; rows carry their owning repository label and `--repo <selector>`
scopes a shared multi-repo store. Manifests are parsed with a real TOML parser; `cargo metadata`
is never invoked and the scan stays read-only. An empty surface or a name miss is a machine-
readable success (exit 0 with a stable diagnostic). Output (JSON or `--format text`) is
deterministic and byte-identical across runs. Rows are declaration facts, never usage or build
proof. See `docs/cli/manifest-deps.md`.

### `eg query churn` (#128)

`eg query churn` ranks Git-tracked files by descending count of distinct commits that
modified them across a `scan-history` temporal store. Every row carries the stable `File`
record ID, the repo-relative path, the integer commit count, and the inclusive commit range
used. Ordering is deterministic (ties break on repo-relative path) and byte-identical across
runs; untracked or ignored paths never appear. The answer states explicitly whether `--limit`
truncated it. See `docs/cli/churn.md`.

### `eg query recency` (#219)

`eg query recency <symbol-scope>` ranks a repository's indexed symbols by LEAST-recent last
change — most dormant first — over a `scan-history` graph/store (issue #219), the
dormancy-triage lane. Each row carries the stable `Symbol` record ID + name (ADR-0004 identity,
never keyed by name so same-name symbols never collapse), the repo-relative path + span at the
last-change commit, the last-change commit SHA + valid time, and a dormancy span (seconds and
whole days) computed as `anchor.valid_time − last_change.valid_time`. A symbol's last change is
the highest-topological-rank commit at which its body differs from its parent snapshot or at
which it was introduced (reusing the #96/#215 lifeline change-detection). Dormancy is measured
against the CURRENT COMMIT per repository (the stamped HEAD when indexed, else the newest
indexed commit — the same anchor `eg query churn` uses for `last_commit`), NEVER wall-clock "now", so
a symbol changed at the anchor commit has dormancy 0 and the ranking is byte-identical across
replays. Ordering is deterministic: `dormancy_seconds` descending, then last-change commit
topological rank ascending, then repo-relative path ascending, then record ID ascending. Both
endpoints parse as UTC instants, never raw string order. Live (non-tombstoned) symbols only — a
deleted symbol is gone, not dormant. Honesty contract: a current-tree-only `eg scan` graph
carries no `Commit` nodes, so recency is UNAVAILABLE (`no_history`, exit 2) rather than implying
every symbol is brand-new; commits present but no attributable symbols is `no_match` (exit 2).
Works over `--graph` and `--data-dir`, honors `--repo` scoping with per-repository anchors (no
cross-repo bleed), and rejects `--limit` outside 1..=500 (`invalid_limit`, exit 1). Read-only,
deterministic, `--format text` view available. See `docs/cli/recency.md`.

A window (`--max-commits` / `--commits-since`) is never silent (#628): every answer read
through one carries `history_window` (a lane that reads only the commits it names ignores the flag), and one that left commits out reads `corpus_mode: windowed_union`. A
commit whose parent is not indexed is a bound, not a change: `recency` and `who` say
`last_change_basis: at_or_before_window_start`, `lifeline` says `in_window_at_start`, and
`origin` exits 2 with `introduced_before_history`. See `docs/cli/corpus-modes.md`.

A store that holds two lines of one repository (a force push, or two windows with a gap) is
answered from HEAD's line (#795): `recency`, `churn`, `hotspots` and `clone-divergence` anchor at
the stamped HEAD when it is indexed, else at the newest indexed commit, count only that commit and
its indexed ancestors, and give the rest as `off_line_commit_count`. The length of a line never
picks the anchor. See "Two lines of one repository" in `docs/cli/corpus-modes.md`.

### `eg query hotspots`

`eg query hotspots` is the churn x complexity fusion that #128 and #162 left out of scope, at
symbol granularity, over a `scan-history` graph/store. Each live Rust callable scores
`hotspot_score = change_count x complexity`: `change_count` counts commits whose recorded body
differs from EVERY parent snapshot present (an introduction is not a change; a merge that keeps
one parent's body is not a second change), and `complexity` is the #162 score of the snapshot at
the current commit per repository (the recency/churn anchor, never wall-clock). Rows also
carry `introduced_complexity` (earliest snapshot) and `complexity_growth`. Live means a snapshot
at the anchor, so code deleted before it never ranks; score 0 (never changed) never ranks.
Ordering: score, change count, complexity (all descending), then path and record ID ascending.
Exit 0 answer, 1 `invalid_limit` (outside 1..=500) / bad `--repo`, 2 `no_history` / `no_match`.
Rows are leads, never proof (`disclaimer` on every answer). Read-only, byte-identical across
runs, `--format text` view available. See `docs/cli/hotspots.md`.

### `eg query panic-reach`

`eg query panic-reach` joins the panic inventories (`unwrap-expect` #223 production sites,
`risk-markers` #210 `panic!`/stub macros outside test code) with the public API surface (#213)
through the call graph. Entry points are public functions (declared or re-exported) and `pub`
methods of public types; a method's owner is the type its `impl` block names, resolved across
modules, imports and re-exports by record ID, never by leaf name (#619). Each walks outbound `CALLS` edges (resolved only; `--include-ambiguous`
widens and rows disclose `path_resolution`) up to `--max-depth` (default 6, max 32, 0 = own body).
Rows carry the reachable site count, per-category counts, the nearest site and one witness chain
(smallest `(parent, edge)` pointer per hop), plus `depth_capped` when counts are lower bounds. The
summary counts clean entry points, unreached sites and top-level (unattributed) sites. Ordering:
reachable sites descending, nearest hop ascending, then path, name, record ID. HEAD-anchored over
history. Exit 0 answer; 1 `invalid_limit` / `invalid_max_depth` / bad `--repo`; 2
`no_entry_points` / `no_panic_sites` / `no_match`. Leads, never proof (`disclaimer`): guards,
indexing, overflow and `assert!` are out of scope. See `docs/cli/panic-reach.md`.

### `eg query unsafe-reach`

`eg query unsafe-reach` joins the unsafe-code inventory (`unsafe-sites` #222) with the public API
surface (#213) through the call graph, sharing `panic-reach`'s entry points, head gate and walk.
Walkable sites are `unsafe` blocks and `unsafe fn` declarations outside test code; `unsafe impl`
sites are counted (`impl_site_count`) and never walked. Every row carries `entry_safety`:
`safe_wrapper` (a safe entry point, so an encapsulation claim to review) or `unsafe_api` (the entry
point is itself `unsafe fn`). Ordering: safe wrappers first, then reachable sites descending,
nearest hop ascending, then path, name, record ID. HEAD-anchored over history. Exit 0 answer; 1
`invalid_limit` / `invalid_max_depth` / bad `--repo`; 2 `no_entry_points` / `no_unsafe_sites` /
`no_match`. Leads, never proof (`disclaimer`): soundness, dependencies, macros and dynamic dispatch
are out of scope. See `docs/cli/unsafe-reach.md`.

### `eg query effects`

`eg query effects` lists Rust functions that call into the world outside the process. It joins the
current unresolved `CALLS` edges with the file's `Import` nodes (parsed back with Tree-sitter) and
matches the resulting path against a closed catalog of `std` entry points, plus their `tokio` /
`async_std` twins in `fs`, `net` and `process`. Kinds, in answer order: `process`, `network`,
`fs_write`, `fs_read`, `env`, `clock`, `exit`; `--also KIND=PATH` adds a dependency's entry points
(`matched_by: also`). One row is one (function, written callee) pair with `path_basis`
(`full_path` / `file_import` / `super_glob`). An import whose path starts with another imported name
is followed to its end. A call whose import is missing, or conflicting at any step, is
counted in `unproven_call_count`, never guessed; a test-code call is counted in `test_row_count`
unless `--include-tests`. `call_span` is present only on the function that holds the file's first
call with that spelling, else `call_span_absent_reason`. `--from <name | record ID>` keeps what one
function reaches over resolved `CALLS` (shared walk with `panic-reach`), with hop, witness and
`depth_capped`. HEAD-anchored over history (head-view eligible, ADR 0015). Exit 0 answer; 1
`invalid_limit` / `invalid_also` / `ambiguous_symbol` / bad `--repo`; 2 `no_rust_functions` /
`scope_not_found` / `no_match` (`--from` names nothing) / `no_effects`. Leads, never proof
(`disclaimer`): methods on existing handles, macros, function values, dynamic dispatch, FFI and
dependencies are out of scope. See `docs/cli/effects.md`.

### `eg query async-blocking`

`eg query async-blocking` lists the calls in async Rust code (an `async fn`, block or closure, or a
hand-written `poll`) that block the thread they run on. It parses each stored body and gives every
call a thread: an async worker, the caller's, one that may block (a closure handed to
`spawn_blocking`, `block_in_place`, `thread::spawn`, or to a function of the repository that does
so, judged per parameter), or unknown. The closure of a lazy iterator runs where the variable that
holds the iterator is used. From each call on a worker it follows resolved `CALLS` through synchronous functions
to the nearest API of a closed catalog (`kind`, worst first: `block_on`, `sleep`, `process`,
`network`, `fs_write`, `fs_read`; `--also KIND=PATH` adds a dependency's). One row is one callee in one
context, with `hop`, `witness`, `path_resolution`, `reached_kinds` and `site_count`. The walk stops at
async functions, which have rows of their own. Everything else is counted: `offloaded_call_count`,
`unjudged_call_count`, `unproven_call_count`, `unread_macro_count`, `depth_capped_call_count`,
`test_row_count` (unless `--include-tests`) and `unreadable_function_count`. `--entry <name | record
ID>` reads one function alone, as if it ran on a worker. HEAD-anchored over history (head-view
eligible, ADR 0015). Exit 0 answer; 1 `invalid_limit` / `invalid_also` / `ambiguous_symbol` / bad
`--repo`; 2 `no_rust_functions` / `scope_not_found` / `no_match` (`--entry` names nothing) /
`no_async_code` / `no_blocking_calls`. Leads, never proof (`disclaimer`): how long a call blocks is
not in the source, and synchronous functions that a framework calls from async code are seen only with
`--entry`. See `docs/cli/async-blocking.md`.

### `eg query lock-order`

`eg query lock-order` lists the orders in which Rust code takes two locks: `then` is taken while a
guard of `first` is alive. It walks each stored body in the order it runs, with the scopes of Rust's
guards (bindings, statement temporaries, `match` / `if let` / `while let` / `for`, `drop`, moves,
condition variables), and joins the functions by the least fixpoint of what each takes, through
calls, returned guards, locks passed as arguments and closures that a function runs under its own
lock. A lock is a declaration: a struct field, a `static`, or a function that returns one. Row
`verdict`, in answer order: `cycle` (other orders lead from `then` back to `first`), `relock` (the
very lock that is held), `same_declaration` (perhaps another instance), `consistent`. A row has both
modes (`exclusive` / `shared`), the best chain as `hop` and `witness`, `named_by` when a caller passes
the locks in, `function_count`, and `path_resolution`: `resolved`, `stated` (the graph has several
candidates and the source states the receiver's type or the module of one) or `ambiguous` (only with
`--include-ambiguous`). `cycles` names every cycle whatever the filters keep. Counted, not guessed:
`unnamed_acquisition_count`, `unproven_call_count`, `unread_macro_count`,
`unreadable_function_count`, `test_order_count` (unless `--include-tests`), `depth_capped`.
`--edition 2021` reads `if let .. else` as before edition 2024. HEAD-anchored over history (head-view
eligible, ADR 0015). Exit 0 answer; 1 `invalid_limit` / `ambiguous_lock` / bad `--repo`; 2
`no_rust_functions` / `scope_not_found` / `no_match` (`--lock` names nothing) / `no_locks` /
`no_lock_orders`. Leads, never proof (`disclaimer`): that two threads run the orders at once is not
in the source, and neither a missing row nor a missing cycle proves safety. See
`docs/cli/lock-order.md`.

### `eg query who-matches`

`eg query who-matches <ENUM>` says what one more variant of a Rust enum does at each place that tells
its values apart. It reads the patterns of the stored bodies of functions, `const`s and `static`s as
rustc does: per place in the matched value (`position`, such as `Some.0`), a new variant goes to the
first unguarded arm that accepts anything there. Row `outcome`, in answer order: `absorbed` (a
catch-all arm takes it), `unclear` (only arms that also look at another part of the value could),
`returns_error`, `panics` (what the catch-all arm ends in), `unmatched` (`if let`, `while let`,
`let .. else`, `matches!`, `==`, `!=` say no) and `stops_compiling` (E0004, E0005). A row has
`form`, `named_variants`, `unnamed_variants` (they go today where a new one would) and
`site_ordinal`; places with the fewest unnamed variants come first. `<ENUM>` is a record ID, a
qualified name or the end of one. Paths are followed through imports, globs, `Self` and re-exports;
when several types of the name are left, the place is counted, never guessed. Counted, not listed:
`test_site_count` (unless `--include-tests`), `unproven_site_count`, `unread_site_count`,
`unreadable_item_count`. `--names <VARIANT>` keeps the places that name an existing variant.
HEAD-anchored over history (head-view eligible, ADR 0015). Exit 0 answer; 1 `invalid_limit` /
`ambiguous_symbol` / `not_an_enum` / `unknown_variant` / bad `--repo`; 2 `no_match` / `no_variants` /
`scope_not_found` / `no_match_sites`. Leads, never proof (`disclaimer`): most catch-all arms are
meant, and only rustc proves that a `match` stops compiling. See `docs/cli/who-matches.md`.

### `eg query dropped-errors`

`eg query dropped-errors` lists the places where a Rust function throws away the error of a file,
process or socket operation. It parses each stored body and reads a closed list of shapes
(`dropped_by`: `let_underscore`, `ok_ignored`, `if_let_ok`, `let_ok_else`, `err_arm`,
`items_skipped`, `ok_to_none`, `fallback_value`), each `silent` (nothing is left of the failure) or
`replaced` (it became an ordinary value). The call that produced the error is joined with the
`effects` lane: it is a cataloged API (`hop: 0`), or a function whose resolved `CALLS` reach one
(`hop`, `witness`, `path_resolution`). `effect` is the worst one reached, in answer order `fs_write`,
`process`, `network`, `fs_read`, `fs_remove` (removals, most often cleanup). A shape that an `Option` fits too is a row only when the API or the
callee's signature says `Result`; there, a call of an `async fn` or an async runtime API without its
own `.await` only drops a future that never ran, which is no dropped error and is not counted (#782).
Everything else is counted: `no_known_effect_count`,
`unjudged_count` (the failure path may report: a macro, a call with arguments, a named state),
`test_drop_count` (unless `--include-tests`) and `unreadable_function_count`. `--from <name | record
ID>` keeps the functions one function reaches. HEAD-anchored over history (head-view eligible, ADR
0015). Exit 0 answer; 1 `invalid_limit` / `ambiguous_symbol` / bad `--repo`; 2 `no_rust_functions` /
`scope_not_found` / `no_match` (`--from` names nothing) / `no_dropped_errors`. Leads, never proof
(`disclaimer`): best-effort cleanup is often meant, and a call whose target the graph does not know
is only counted. See `docs/cli/dropped-errors.md`.

### `eg query test-hazards`

`eg query test-hazards` lists the Rust tests (functions with an `entry_point` of `test`) from which
outbound resolved `CALLS` reach a hazardous call: `env_write`, `network`, `sleep`, `random`, `clock`,
`env_read`, `process`. Calls come from the `effects` lane, test code included, plus a closed list of
`std` sleeps and `tokio`, `async_std`, `chrono`, `rand`, `uuid` and `assert_cmd` entry points;
`--also HAZARD=PATH` adds more (`matched_by: also`). Files and process exit are no hazard. `tests` has
one entry per hazard with the nearest call, `hop`, `witness` and `source_count`; `sources` has one row
per (function, API) with `test_count`. `--test` takes a record ID, a qualified name, or the name the
harness prints (matched against the file for `tests/**`); an exact name wins. Order: tests by
distinct hazards descending, nearest hop, path, position, name, ID; sources by `test_count` descending,
hazard, path, position, name, API, ID. `--limit` cuts each list and `tests_truncated` /
`sources_truncated` say so. `--max-depth` cuts are counted in `depth_capped_test_count`. HEAD-anchored
over history (head-view eligible, ADR 0015). Exit 0 answer; 1 `invalid_limit` / `invalid_also` /
`ambiguous_symbol` / bad `--repo`; 2 `no_tests` / `scope_not_found` / `no_match` (`--test` names
nothing) / `no_hazards`. Leads, never proof (`disclaimer`): calls that a macro's expansion adds and what a
child process does are out of scope. See `docs/cli/test-hazards.md`.

### `eg query hash-order`

`eg query hash-order` lists the iterations over a randomly seeded `HashMap` / `HashSet` (`std`,
`hashbrown`, `ahash`) whose order can reach a result. Stored function bodies are parsed with
Tree-sitter; a collection's type comes from an annotation, a constructor, a struct field or the
return type behind a resolved `CALLS` edge (`type_basis`), read through the file's imports. Each
iteration is `exposed` (`collected`, `appended`, `written`, `first_match`, `tie_break`, `position`,
`float_sum`), `unclear` (`passed_on`, `loop_effect`, `heap_order`, `maybe_sorted`, `tie_break`,
`first_match`, `float_sum`; a row only with `--include-unclear`) or settled (counted). Settled is an
allow-list: a step or a shape the lane does not know is `unclear` (#744). `retain` and `extract_if`
count as iterations, their closures included. A list the same function sorts later on every path is
settled, and so is a local `BinaryHeap` drained in order. A
collection with its own hasher argument is left out; one no import proves is counted in
`unproven_site_count`; test code in `test_site_count` unless `--include-tests`. Rows cite the
function's span and a `site_ordinal`, with `site_span_absent_reason`, because stored bodies keep no
line breaks. `--from` keeps what one function reaches over resolved `CALLS`, with hop, witness and
`depth_capped`. HEAD-anchored over history (head-view eligible, ADR 0015). Exit 0 answer; 1
`invalid_limit` / `ambiguous_symbol` / bad `--repo`; 2 `no_rust_functions` / `scope_not_found` /
`no_match` (`--from` names nothing) / `no_hash_order`. Leads, never proof (`disclaimer`): macro
arguments, `{:?}` and serialization of a map, and types nothing states are out of scope. See
`docs/cli/hash-order.md`.

### `eg query call-habits`

`eg query call-habits` lists production functions that skip a call their peers make. A habit is an
(anchor, companion) pair: at least `--min-support` (5) callers of the anchor, and at least
`--min-confidence` (80) percent of them, also call the companion; an anchor that calls the companion
itself makes none. Only `resolved` and unlabelled `CALLS` between non-test functions count. A break is
counted in `explained`, never listed, when a callee makes the call (`delegated`), the body names the
companion or holds an ambiguous call to it (`named`), or every known production caller makes the call
(`covered_by_callers`). One row per (function, missing companion) under its strongest habit, ranked by
`(keeper_count + 1) / (caller_count + 2)` compared exactly in integers, then path, position, name and
record ID. `--under` narrows rows, never what habits are learned from. HEAD-anchored over history
(head-view eligible, ADR 0015). Exit 0 answer; 1 `invalid_limit` / bad `--repo`; 2 `no_functions` /
`scope_not_found` / `no_habits` / `no_broken_habits`. Leads, never proof (`disclaimer`): unresolved and
external calls, and the order, arguments and conditions of calls, are out of scope. See
`docs/cli/call-habits.md`.

### `eg query stale-mentions`

`eg query stale-mentions` joins the code spans of the working tree's prose (Markdown outside fences,
and Tree-sitter comments of the four languages; `src/prose_mentions.rs`) with the deletions on record
(the `query symbol` deletion rules). A span counts only when it is a source path or a symbol name as a
whole; no other prose leaves the reader. A row needs a recorded symbol whose name ends with the written
one, or a recorded file at that path, and no current code the text could mean. Verdicts: `gone`,
`name_reused` (qualified name absent, last part still in the code). An unqualified name the code
outside comments still uses is counted in `still_used_name_count`; a plain lowercase word in
`plain_word_count`. Rows cite the line, the deleted record with `deletion` (symbols) and
`last_recorded_commit`, and at most 3 `current_leads`. HEAD-anchored over history (head-view eligible,
ADR 0015). Exit 0 answer, empty included; 1 `invalid_limit` / `invalid_repo_path` / bad `--repo` /
`repository_required`; 2 `no_deletions_on_record` / `scope_not_found`. Leads, never proof
(`disclaimer`): text about the past names deleted code on purpose (`--exclude`). See
`docs/cli/stale-mentions.md`.

### `eg query advisories`

`eg query advisories` joins the locked versions of directly-declared Cargo dependencies
(`manifest-deps` #180) with a local RustSec advisory-database checkout named by `--advisory-db`
(read only, never fetched) and the graph's import (#444) and alias-resolved external call (#258)
sites. A version is affected when it lies in no `patched` and no `unaffected` range, matched as
RustSec does (ordered ranges over semver precedence, so prereleases are ordered, not excluded);
withdrawn advisories are counted, never reported. Each affected (declaration,
advisory) row carries an `exposure` lead: `affected_function_called` > `affected_path_imported` >
`crate_referenced` > `no_reference_seen`, counted only for sites the declaring package owns,
with the sites behind it. Ordering: exposure, kind, crate, advisory id, manifest, record ID. Exit 0
for an answer, including a clean one (`no_affected_dependencies`); non-zero
`advisory_db_unreadable` / `advisory_db_unrecognized`. Skipped advisory files and unlocked
declarations are typed diagnostics (`skipped_advisory`, `version_unknown`). The database path is
never echoed. Leads, never proof (`disclaimer`): transitive dependencies, features, method calls
on values and macros are out of scope. See `docs/cli/advisories.md`.

### `eg query advisory-paths`

`eg query advisory-paths` covers what `advisories` leaves out: it parses the `Cargo.lock` named by
`--lockfile` (never running cargo), matches every **transitive** package (neither a source-less
root nor a root's direct dependency, the "head") against the same local advisory-db with the same
version rules, and lists for each affected package every (root, head) that reaches it with the
shortest chain (ties broken on the sorted (name, version, source) sequence; chains never pass
through a root). Exposure: `via_referenced_dependency` > `via_unreferenced_dependency` >
`via_undeclared_dependency`, from the head's code sites as `advisories` counts them. Ordering:
exposure, kind, package, version, source, advisory id. Exit 0 for an answer, including
`no_affected_transitive_packages`; non-zero `lockfile_unreadable` / `lockfile_unrecognized` /
`advisory_db_*`. A wrong or stale lockfile is disclosed (`lockfile_roots_not_in_graph`,
`lockfile_version_drift`), unresolvable dependency entries are `unresolved_lock_dependency`. No
host path is echoed. Leads, never proof: targets, features and dependency kinds are not in a
lockfile. See `docs/cli/advisory-paths.md`.

### `eg query producer-drift` (#234)

`eg query producer-drift` audits stored producer identity against the running binary
(issue #234): every code-graph record whose recorded `egregore_version` and/or grammar
component versions differ from the current extractor is flagged, grouped by the distinct
producer signature `(producer_kind, egregore_version, component set)`, with per-field
mismatches and per-record file/span handles. Only code-graph-extraction producers
(`code_graph_extractor`, `history_replay`, `incremental_cache`) are compared; agent-memory
and importer producers land in a never-flagged `non_code_producer` bucket and
`legacy_pre_v1` records keep their own bucket, never merged. A single-binary store yields
an explicit empty drift result (`no_drift` diagnostic, exit 0) — zero false positives.
Read-only: reports what re-extraction could change, never re-extracts or mutates the
store, and drift never changes the exit code. Output (JSON or `--format text`) is
deterministic and byte-identical across runs. See `docs/cli/producer-drift.md`.

### `eg query cycles` (#138)

`eg query cycles [scope]` enumerates dependency cycles among files over the already-extracted
edges: resolved cross-file `CALLS` edges (issues #152/#134) and import declarations that
name-resolve to exactly one in-repo defining file. `ambiguous`/`unresolved`/unlabeled
cross-file CALLS edges and ambiguous imports are excluded from cycle detection and tallied —
ambiguity never fabricates a cycle and an unlabeled edge is never treated as resolved.
Import name resolution is Rust-only in this slice; non-Rust imports are excluded and tallied
with a diagnostic, never silently reported acyclic.
Each cycle lists the ordered member files closing the loop, with stable record IDs,
repo-relative handles, and the citable records behind every closing edge. Cycles are
canonical (rotated to the lexicographically smallest member, reported once, sorted by a
stable key) and byte-identical across runs. The optional scope handle (symbol name/record ID
or file path) filters to cycles through that node — the pre-refactor check. An acyclic graph
is an explicit success (exit 0 with an `acyclic` diagnostic), not an error. Over a `scan-history`
store this lane now defaults to the HEAD-anchored corpus (files/edges current at each repository's
stamped HEAD; a cycle present only at an earlier commit is excluded); `--all-history` opts into the
union of all commit snapshots (the pre-#456 default) and `--at-head` forces head — mutually
exclusive with each other (exit 1 `unsupported_combination`), disclosed via
`corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (issue #456; see `docs/cli/corpus-modes.md`).
See `docs/cli/cycles.md`.

### `eg query verification-coverage` (#109)

`eg query verification-coverage [scope]` partitions the issue #213
externally-reachable public API surface into verification-covered and uncovered
symbols by joining the recorded verification-domain nodes (`Verification`,
`CommandRun`, `TestRun`, `ProofResult`, `CIStatus`, `CommandEvidence`,
`BenchmarkRun`, `CoverageReport`, or any `domain: verification` node) over the
evidence-link edge/citation registry — never a `#[test]`/coverage-tool grep and
never a build or coverage run. A public symbol is COVERED when a verification
node links to it directly (any evidence-link label, `link_level: symbol`) or to
its containing file via `TOUCHED_FILE`/`FAILED_ON` (`link_level: file`), over
both edge directions and both representations (graph edges and `EvidenceLink`s
carried on a node); an agent-memory node linking to it NEVER confers coverage.
This is a capability-degradation lane by default (mirroring `undocumented`'s
`doc_facts_unavailable`): because no trunk writer links a verification node to a
code Symbol/File, a store with no verification records (`no_verification_records`)
or with verification records that never link to code (`no_verification_code_links`)
yields an explicit `verification_facts_unavailable` verdict (exit 0) with EMPTY
buckets — it NEVER floods every symbol into "uncovered". Absence of recorded
evidence is a prioritization signal, never proof that code is untested,
unverified in reality, unsafe, or broken; presence is a recorded link, never
proof of correctness or that a test/proof passed. Covered rows cite each
crediting verification record ID + kind + edge label + link level. The optional
scope handle resolves as record ID, exact symbol name, or segment-aware
repo-relative path prefix (`src/alpha` never matches `src/alphabet`); a scope
matching no in-store code item exits 2 (`scope_not_found` for a path, `no_match`
for a name/id). `--repo` scopes both endpoints (a link counts only within the
scoped repository), `--at <sha>` pins a single-commit surface snapshot, and
`--limit` (default 500, max 1000) truncates each bucket independently with a
`results_truncated` diagnostic. Read-only, allow-list-only output (never raw
payloads), deterministic and byte-identical across runs. See
`docs/cli/verification-coverage.md`.

### `eg query verification-freshness` (#111)

`eg query verification-freshness [scope]` ages the verification evidence
`verification-coverage` finds (issue #111): for every `TestRun`/`CIStatus`/
`BenchmarkRun`/`CoverageReport`/`ProofResult` record citing code via
`FAILED_ON`/`MENTIONS_SYMBOL`/`TOUCHED_FILE`, it returns a per-citation
freshness verdict — `current`/`stale`/`unresolved`/`unanchored` — so a
`TestRun status=pass` recorded 40 commits ago whose cited symbol has since
drifted is never handed back as authoritative green with no signal it moved.
Distinct from `eg query evidence-freshness` (#85, which ages agent-memory
`Observation`/`Decision` citations, a different domain and trust class) —
the command name differs precisely to avoid colliding with that existing
lane. A verdict is a FRESHNESS LEAD, never a re-judgment of pass/fail: a
`stale`/`unresolved` row states only that the verified basis moved, never
that the recorded `status` is now wrong, that the code is broken, or that it
is correct/safe; the verification record's own `status` is echoed verbatim,
never rewritten. The anchor is `temporal.git_commit` (paired with its
`temporal.valid_time`) when present, else `executed_at` — a deliberate
precedence decision, since the one real trunk writer (`eg capture-tests`,
issue #165) populates only `executed_at` today. Triggers are REUSED, never
re-derived: a `SemanticDrift` record whose `prior_record_id` matches the
cited handle and postdates the anchor (`drift_record`); a later code-graph
version of the SAME cited record ID with a different content hash
(`content_change`, sharing `eg query evidence-freshness`'s `content_hash`/
`content_differs` signal); and, only with `--repo-path <dir>` supplied, a
live BLAKE3 re-hash of the artefact at `source_artifact_path` against the
recorded `source_artifact_hash` (`artifact_hash_changed`) — a mismatch is
`stale` regardless of anchor, and this trigger is simply NOT evaluated
without `--repo-path` (never assumed to match). No false staleness from
neighbors (AC5): every trigger matches the exact cited record ID, never the
containing file blob, so a sibling symbol's drift never leaks onto an
unrelated citation. A verification record with multiple citations gets one
row per citation, never collapsed. This lane always reads the
history-inclusive store view (like #85, unlike the corpus-mode-flipped
lanes) since the anchor comparison needs the code version current AT the
anchor, which can be a superseded pre-drift version; it does not participate
in the `--all-history`/`--at-head` contract. The optional scope handle
resolves as record ID, exact symbol name, or segment-aware repo-relative
path prefix; a scope matching no in-store code item exits 2
(`scope_not_found`/`no_match`), and a name matching more than one live code
item exits 1 (`ambiguous_scope`). `--repo` scopes both the verification
record and its cited handle; `--stale-only` returns only `stale`+`unresolved`
rows, with an empty result reported via the stable diagnostic
`no_stale_verification_records` — never silently; a store with zero
verification records reports `no_verification_records_in_store` (exit 0, not
an error). `--limit` (default 500, max 1000) truncates with a
`results_truncated` diagnostic. Known limitation: liveness uses a
store-wide (not per-repository) tip-commit frontier, unlike #85's
multi-round #203/#204/#454/#559 scoping — scope with `--repo` in a
multi-repo store to avoid it. Read-only, allow-list-only output (never raw
stdout/stderr/summary text), deterministic and byte-identical across runs.
See `docs/cli/verification-freshness.md`.

## Protected artifacts and audits

### `eg protected` (#60)

Protected raw-artifact commands (issue #60):

```powershell
# Preview (no writes) — compute hashes and handles only
cargo run -- protected capture --manifest evidence.jsonl --store .egregore/protected

# Enabled — store raw bytes for each entry
cargo run -- protected capture --manifest evidence.jsonl --store .egregore/protected --protected-raw-artifacts --producer op-1

# Retrieve by handle (verifies BLAKE3 hash before returning bytes)
cargo run -- protected get protected:v1:<hex> --store .egregore/protected --operator op-1 --out retrieved.txt

# List metadata (no raw bytes)
cargo run -- protected list --store .egregore/protected
```

`eg protected capture` captures raw transcript text, command output, patch bytes, task/issue
narratives, and generated reports into a local content-addressed store that the graph, query,
and semantic surfaces never read. Disabled by default; enabled with `--protected-raw-artifacts`.
After sources are moved or deleted, payloads remain retrievable by stable handle with BLAKE3
hash verification. See `docs/cli/protected-artifacts.md` for the full operator workflow.

### `eg audit citations` (#65)

Citation-completeness audit (issue #65):

```powershell
# Gate over a local JSONL graph (semantic reported disabled without embeddings)
cargo run -- audit citations --graph graph.jsonl        # exit 0 pass, 1 gate fail, 2 load error

# Gate over an embedded store (drives the semantic workflow too)
cargo run -- audit citations --data-dir .egregore --min-code-citation 0.95
```

`eg audit citations` drives every public query workflow over a seeded local record set and
reports, per workflow and overall, whether returned rows carry the citation handles their
trust class requires. The default gate fails when fewer than 95% of code-answer rows carry a
stable record ID plus a repo-relative file/span handle (or a documented absent-span reason),
or when any non-code trust-class row lacks a source/evidence/policy handle. Log-domain coverage
(issues #328, #376): the audit drives all three log query workflows that return
`runtime_observation` rows — `log-deltas` (#326), `error-context` (#324), and the subsystem
`log_signatures` section (#325) — gating every returned runtime-observation signature
row on a well-formed `log:v<N>:` record ID (version-agnostic via `strip_log_id_prefix`, so
current `log:v3:` and any legacy handle both satisfy it) PLUS its `LogSource` provenance
(source path + `source_artifact_hash`, resolved through an at-least-one present
`CAPTURED_FROM`/`AGGREGATES` `LogSource`; the `log:v<N>:` ID satisfies the template-hash
requirement, a disclosed schema shape). The requirement is class-wide, so ANY other lane that surfaces a log row (e.g. `memory`)
applies it too. `runtime_observation` is its own rate-gated lane at the strictest default
`--min-log-citation 1.0` (validated to [0,1]; out-of-range exits 2), separate from the binary
non-code gate; a below-threshold lane emits `below_log_citation_threshold` naming the SPECIFIC
failing workflow (never a hard-coded `log-deltas`). Resolved-frame and
overlapping-symbol-delta rows are audited as code rows. Standing invariant: an agent-authored
claim is never counted as evidence for itself, and a runtime observation is never counted as
verification. Output is deterministic and redaction-safe — record IDs, handles, hashes,
markers, and counts only, never raw payloads (including log excerpts). See
`docs/cli/citation-audit.md`.

### `eg audit token-cost` (#84)

Query-answer token-cost gate (issue #84):

```powershell
# Measure eg answer token cost vs the ripgrep baseline over a pinned corpus
cargo run -- audit token-cost                                  # exit 0 pass, 1 gate fail, 2 load error
cargo run -- audit token-cost --min-ratio 5                    # stricter savings floor
```

`eg audit token-cost` measures, per question class (exact-symbol, file-defines,
semantic) and in aggregate, the baseline-to-Egregore token-savings ratio with raw counts,
using one pinned deterministic token-count method (`word-punct-v1`) on both sides. The grep
baseline is computed in-process (no ripgrep dependency, no network). Correctness is held
constant: an answer counts only if it carries the expected record ID plus a repo-relative
file/span or commit handle; an uncited answer is a miss, not a win. A class below threshold
yields a distinct exit code and a `below_token_savings_threshold` diagnostic naming the class
and ratio. Output is deterministic and redaction-safe. See `docs/cli/token-cost.md`.

### `eg audit control-catalog` (#337)

SOC2 control-catalog loader/validator/pin (issue #337):

```powershell
cargo run -- audit control-catalog                              # exit 0 valid, 2 load/parse error
cargo run -- audit control-catalog --catalog path/to/soc2.json  # validate a catalog file
cargo run -- audit control-catalog --format text                # human-readable summary
```

`eg audit control-catalog` loads, validates, and BLAKE3 hash-pins a versioned
SOC2 control→evidence-class catalog (the embedded `soc2-v1` by default, or a
`--catalog` override). It checks the schema-version tuple
`(control_catalog, ControlCatalog, 1)` and the closed 11-value evidence-class
vocabulary, then prints a deterministic single-line report carrying the catalog
identity, its `control_catalog:v1:<hex>` hash-pin handle, and the per-control
evidence-class map (`required`/`optional`). Pure, offline, read-only;
byte-identical across runs. Unknown schema version, unknown evidence class,
invalid requirement, duplicate control ID, duplicate evidence class, malformed
JSON, and unreadable files exit 2 with a redaction-safe JSON error.
Input normalization mirrors the hash contract: a leading UTF-8 BOM and CRLF
line endings are both stripped before parsing (neither fails the parse nor
perturbs the pin), and a declared `version` that is not an in-range JSON
integer literal (`1.5`, `-1`, `2^32`, even `1.0`) reports
`unknown_schema_version` echoing the declared tuple rather than a value-free
`malformed_json`. Every catalog-sourced string an error envelope echoes
is control-character-sanitized and length-capped (`CATALOG_FIELD_MAX_CHARS`),
and `--format text` neutralizes control characters in `catalog_id`/
`control_id`/`title` — catalog values are operator/attacker-controlled (#104
doctrine). The `(control_catalog, ControlCatalog, 1)` tuple is a document
contract registered in `docs/schema/schema-versioning.md` (§1 table + #337
Coordination Note), deliberately off the `GraphRecord` reader path.
The catalog maps a control ID to Egregore evidence classes — not an
interpretation of the AICPA criteria and not legal advice; evidence of process
execution, never proof of control effectiveness. This is the catalog surface
only; evidence-pack assembly is #338 (whose `verify` Integrity check re-checks
the #337 three-way requirement semantics from the pack alone, rejecting
verdict-scalar overclaims — see `docs/cli/evidence-pack.md`). See
`docs/cli/control-catalog.md` and `docs/controls/README.md`.

### `eg audit evidence-pack` (#338, #340)

Control-scoped, time-windowed evidence-pack assembly + verify (issue #338):

```powershell
cargo run -- audit evidence-pack assemble --control CC8.1 \
  --from 2026-03-01T00:00:00Z --to 2026-04-01T00:00:00Z --graph history.graph.jsonl
cargo run -- audit evidence-pack assemble --control CC8.1 \
  --from <T0> --to <T1> --data-dir .egregore --min-review-coverage 0.8
cargo run -- audit evidence-pack verify pack.json   # exit 0 clean, 1 defect, 2 load error
```

`eg audit evidence-pack assemble` builds a deterministic, redaction-safe pack
scoped to one control and one half-open valid-time window (`from <= t < to`),
composing the #337 catalog (id/version/`control_catalog:v1:` hash pin echoed in
the manifest), #68 bundle scrub-to-hash + integrity/coverage/safety verify
mechanics, #65 citation classification (reused byte-for-byte for the citation
gate), #118/#157 section-level delta disclaimers, #103 pre-ingest validation,
#60 protected handles (raw bytes never enter), and the #333 PR head/base/merge
SHA fields. Every catalog class the control maps becomes a section, always
present even when empty; class availability drives `evaluate_requirement`'s
three-way outcome, so a required class with no records anywhere gate-fails
(`required_class_unavailable`) while an optional one degrades to
`{"status":"unavailable","unavailable_reason":...}` +
`evidence_class_unavailable` (log-domain classes report `log_domain_absent`).
Per-record valid time resolves `temporal.valid_time -> node valid_time ->
executed_at`; a class-relevant record with no resolvable valid time is excluded
under a counted `missing_valid_time` diagnostic. The closed `gaps` enum is
`{merged_pr_without_approving_review, approval_precedes_final_head,
review_unanchored_no_commit_sha, commit_outside_any_pr, missing_valid_time}`;
each row cites its source record IDs. Because issue #334 (the `review_commit_sha`
field / `REVIEWS_COMMIT` edge) is not yet merged, the two #334-dependent gap
classes detect their backing facts at runtime and, when absent, emit a single
`capability_unavailable` diagnostic naming #334 with zero rows — never
fabricated, and wired to populate once #334 lands. Exit 0 when every verdict
passes (an empty window is a vacuous success), 1 on any verdict failure (report
still printed) including review coverage below `--min-review-coverage` (default
1.0), 2 on usage/load errors (`unknown_control` naming the known IDs,
`reversed_window`, `invalid_timestamp`, both/neither input flag, unreadable
store/graph/catalog). Output is byte-identical across runs and across `--graph`
vs `--data-dir`, allow-list only (IDs, handles, hashes, bounded labels, valid
times, counts — never bodies), reads no wall clock unless `--captured-at` is
pinned, and carries this verbatim manifest disclaimer: "rows are recorded
observations of process execution as imported; never proof of control
effectiveness, compliance, or completeness; absence of a record means no
imported evidence, not no event; not an auditor opinion". `eg audit
evidence-pack verify <path>` re-checks a pack offline (Integrity, Coverage,
Safety, Window-consistency). Use `eg bundle export` instead when you want a
record-closure-scoped bundle rather than a control/window-scoped pack.
Issue #340 folds runtime log-graph incident evidence (foundation: umbrella #319,
#320 `ErrorSignature`/fingerprint scan, #322 `FRAME_RESOLVES_TO`, #326
log-deltas) into the CC7.2/CC7.3 sections — pure pack-side population, no new
graph domain/kind/edge/trust class. `error_signatures` rows carry each signature's
`log:v3:` ID, severity, `template_hash`, `frame_chain_hash`, first/last-seen
**clipped to the window**, content-addressed `protected:v1:` exemplar handles
(handle + hash only, never log text, #60 discipline), and each `FRAME_RESOLVES_TO`
join with its `frame_resolution` label propagated verbatim (#152/#134).
`occurrence_buckets` use a **class-specialized interval-intersection** window rule
(a bucket whose hour `[bucket_start, +1h)` intersects `[from, to)` is included
whole, no interpolation — NOT the point predicate), summing occurrences over
in-window buckets only, ordered by `(signature record_id, hour)`.
`remediation_links` is a derived join `ErrorSignature -> FRAME_RESOLVES_TO ->
Symbol -> CHANGED_IN -> Commit` (capability probe: available when all three fact
kinds exist) with commit valid_time >= the signature's window activity, carrying
`frame_resolution` verbatim and citing signature+symbol+commit+verification IDs;
its leads ride the section `log_summary` with zero hashed rows (a remediation
commit may fall outside the window), and `verify` enforces that empty-row bound as
the section's membership exemption. Log rows are trust class `runtime_observation`,
never tallied `source_fact`/`verification_evidence`. Epistemic boundary: occurrence
counts are recorded ingestion of the scanned sources, not guaranteed-complete
telemetry; remediation links are leads, never causal claims. No catalog change
(the CC7.x classes stay optional in `soc2-v1`; a `required` flip is deferred to a
future soc2-v2). See `docs/cli/evidence-pack.md`.

### `eg audit review-coverage` (#339)

`eg audit review-coverage --from <T0> --to <T1>` (over `--graph` XOR `--data-dir`,
issue #339) is a standing citable review-coverage gate: for every PR merged in the
half-open valid-time window `[from, to)` keyed on `merged_at` it classifies the PR
into the CLOSED verdict set `{covered, approval_stale_head, self_approved_only,
uncovered}` and gates on `covered / merged_prs` against `--min-coverage` (default
1.0). Its per-PR derivation is the SINGLE shared implementation
(`evidence_pack::derive_review_coverage`) that #338's evidence-pack
`review_coverage` section and `merged_pr_without_approving_review` gap also call —
the pack with lenient options, this lane with its strict `--require-non-author` /
`--require-final-head` defaults (both on) — so the two surfaces never diverge.
Substrate: #333 PR fields (`merged_at`/`head_sha`/`merge_commit_sha`/
`system_native_id`), #334 review anchors (`review_commit_sha`), imported by #46;
#335 identity nodes are NOT merged, so the non-author check compares recorded
author LOGINS and degrades to an `identity_unavailable` sub-label without them,
never fabricating a self-approval and never inventing an `ExternalIdentity` kind.
A stale approval degrades to `approval_stale_head` only under `--require-final-head`;
a review lacking a `review_commit_sha` anchor degrades to an `approval_unanchored`
sub-label, never guessed stale; an anchored approval whose PR carries no `head_sha`
cannot confirm the final head, so it degrades to `approval_stale_head` +
`head_sha_unavailable` rather than silently counting `covered`. Every row cites the PR Task ID + `system_native_id`
+ `merge_commit_sha`; covered rows also cite the approving Review ID +
`review_commit_sha` + approver login. Windowing reuses #338's half-open
`merged_at` semantics; a PR with no window-resolvable merge time is excluded under
a counted diagnostic and an empty window is a vacuous pass (`empty_window`, exit 0).
Below threshold exits 1 with the full report and a
`below_review_coverage_threshold` diagnostic naming the ratio and failing PR IDs;
usage/load errors (reversed window, invalid timestamp, both-or-neither input flag,
out-of-range `--min-coverage`) exit 2. Measures RECORDED review execution — never
GitHub branch-protection configuration, review quality, or unrecorded reviews
elsewhere. Pure core, allow-list-only output, byte-identical across runs. Also
wires the two #334-dependent evidence-pack gap classes
(`review_unanchored_no_commit_sha`, `approval_precedes_final_head`) to their real
derivation now that #334 is merged, emitting the `capability_unavailable`
diagnostic only for a pre-#334 store with no reviewed-commit facts. See
`docs/cli/review-coverage.md`.

### `eg audit criteria-coverage` (#115)

`eg audit criteria-coverage --graph <g>|--data-dir <d>` is the store-wide
acceptance-criterion verification-coverage census and proof-gap gate (issue #115)
— the roll-up neither `eg query task` (#48, ONE named task's evidence),
`eg query verification-coverage` (#109, code SYMBOLS lacking verification), nor
`eg audit memory-health` (#94, agent-memory) can give: "across all imported work,
which acceptance criteria are actually proven, and which tasks are marked done
while owning unproven criteria?" Every live `AcceptanceCriterion` lands in exactly
ONE of a CLOSED, mutually exclusive 6-bucket set that sums to `total_criteria`:
`proven`, `failed_evidence`, `dangling_evidence`, `non_verification_evidence`,
`inconclusive_evidence`, `unverified`. `proven` means ONE thing — the criterion is
CLOSED BY A PASSING VERIFICATION RECORD via a live `CLOSES_ACCEPTANCE_CRITERION`
link (edge OR the denormalized `verification_link_id`, both read). Being a
verification record takes THREE checks, not one: a `verification:v<N>:` record ID,
a `NodeKind` the verification domain permits (the SAME `VERIFICATION_DOMAIN_KINDS`
list the daemon write path enforces, now shared so the two cannot fork), and NOT
the criterion itself. The prefix alone is insufficient because the embedded ingest
path does not run the daemon's `validate_verification_domain_records`, so a store
really can hold an `Observation`/`Task`/`AcceptanceCriterion` carrying a
`verification:v1:` id — each of which a prefix-only gate would certify as proof.
Never proven from `Task.status`, never from the criterion's own
`AcceptanceCriterion.status: verified` (echoed as `criterion_status` for citation,
never read for bucketing), never from a commit message, prose, semantic
similarity, or any `agent_memory:v<N>:` record whatever its kind (notably the
`CommandEvidence` `eg write command-evidence` mints from an agent-supplied
`--exit-code`). HONEST LIMIT — the gate proves the closing record was MINTED as
verification evidence, NOT that its outcome was independently observed:
`eg write verification --status pass` mints a `verification:v1:` `Verification`
whose status comes straight from its caller, and the Claude Code / Antigravity
transcript importers mint verification-domain `Verification` records from what a
transcript SAID a test command did (their per-command `CommandRun`s are
`agent_memory:v1:` since #591, so a transcript's `echo hello` can never close a
criterion or back a claim); only `eg capture-tests` parses an independent libtest artifact.
Rather than silently rank writers, every closing link discloses the
`producer_kind` that wrote it (which does NOT fully discriminate —
`eg capture-tests` and `eg write verification` both record `observation_writer`),
so `proven` reads as "there is a passing verification record here", never
"someone confirmed this works". Pass/fail is the SINGLE SHARED
`verification_outcome` rule in `src/query/trust.rs` (passing
`pass`/`passed`/`success` or, absent a status, `exit_code == 0`; failing
`fail`/`failed`/`failure`/`error`/`errored`/`timeout`/`timed_out`, a non-zero exit
code when the status is absent, OR an UNRECOGNIZED status paired with a non-zero
exit code — so a `cancelled`/137 or panicking `unknown`/101 run is not filed as
merely inconclusive; everything else, including `skip`, INCONCLUSIVE, fail-closed),
reused verbatim so this census and the derived `agent_verified` trust class cannot
drift; a disjointness test pins the two vocabularies apart. Bucket precedence is
FAIL-CLOSED (`failed_evidence` > `dangling_evidence` > `ambiguous_versions` >
`non_verification_evidence` > `inconclusive_evidence` > `proven` > `unverified`),
so a passing link can never mask a failing or dangling one; every handle rides on
the row in `closing_links` with its own closed-set `resolution` so the derivation
is auditable rather than asserted. ORDERING: Egregore writes graph JSONL with
lexicographically SORTED lines (`Graph::to_jsonl`; only `eg export` keeps the write order of one id), so over `--graph`
the relative order of two writes of one id says NOTHING about which is current —
this lane therefore never decides an outcome by position: when live versions of a
closing record DISAGREE the link resolves `ambiguous_versions` and the criterion is
never `proven` (an agreeing idempotent re-ingest still decides normally). The
residual limit is liveness — a record tombstoned then re-added is indistinguishable
from one merely tombstoned in a sorted graph — so `--data-dir` is the
AUTHORITATIVE current-state read. The CLAIMED-DONE-BUT-UNPROVEN set names criteria
owned by a Task in a closed/done state that are not `proven`, each citing
criterion + parent-task + closing-verification handles; ownership reads BOTH
`OWNED_BY_TASK` and `parent_task_id`, the field is DISPLAYED on disagreement (with
`criterion_parent_task_conflict` reported) but the done test WIDENS over every
candidate parent, because narrowing it would be fail-open in the one metric the
command enforces; the comparison is trimmed and case-insensitive.
`done_task_statuses` is echoed into every report and is `["closed_completed"]`
ALONE — `closed_dropped` is closed but claims no completion; the symmetric case
(`AcceptanceCriterion.status: superseded`, which IS counted) is disclosed via
`superseded_criteria_counted` rather than left invisible. Every ratio reports
`{numerator, denominator, ratio}` and NEVER a bare percentage; a zero denominator
reports `ratio: null` (never a divide-by-zero, never a fabricated `0.0`) with the
stable `no_acceptance_criteria` diagnostic and is a VACUOUS PASS. The gate is
`--min-proven-ratio` (default 1.0) and `--max-claimed-done-unproven` (default 0):
exit 0 met, exit 1 breached (full report still printed with a `breaches` array
naming each metric, observed value, and bound), exit 2 usage/load — an
out-of-range or non-finite threshold is an ERROR, never a clamp. Output is
allow-list only BY FIELD NAME, and because several emitted VALUES are read back
from a store no writer fully validates (`status` is a documented FREE STRING with
no enum enforcement; a dangling `handle` is reported with its original text
precisely because nothing validated it), the pure core applies two rules both
transports inherit: free text (`status`, `verification_kind`, `criterion_status`,
`parent_task_status`) is control-sanitized and length-capped at
`CRITERIA_FIELD_MAX_CHARS` via the SAME #104 helper the semantic-index refusal
path uses, while HANDLES (record IDs, `handle`, paths, `source_handle`,
`external_link_id`, diagnostic `record_ids`) are control-sanitized but NEVER
truncated (a truncated handle stops being a citation). Without this a crafted
record could forge an entire extra `bucket=proven` row in `--format text` and emit
an ANSI escape clearing the reader's terminal; a test plants exactly that payload.
`--format text` carries the same citable evidence per row as the JSON (closing
links with resolution + producer, proving record, path/span, source handles,
diagnostic record IDs); the JSON remains the complete contract. Pure and
deterministic (no I/O, no wall clock, byte-identical across 5 runs in both formats
and independent of record order), strictly read-only (`--data-dir` reads a
throwaway copy; a fixture fingerprints every store file before and after), and
`--graph`/`--data-dir` produce the IDENTICAL report on identical input. TRANSPORT
NOTE: ingest enforces referential integrity for EDGES, so a closing EDGE to a
never-written target cannot exist in a store (that flavour of `dangling_evidence`
is `--graph`-only), but the same handle in the `verification_link_id` FIELD
ingests cleanly and IS reachable over `--data-dir`, as is the tombstoned-target
flavour. A poor coverage number is a reason to REVIEW/VERIFY, never proof that any
one task is wrong; absence of closing evidence means no imported proof, not that
the work is broken. This slice only MEASURES — it never auto-closes,
auto-verifies, re-runs tests, or edits any status, and introduces no new graph
domain, node kind, edge vocabulary, importer, trust model, or schema version. See
`docs/cli/criteria-coverage.md`.

### `eg write` rejections name the accepted shape (Wayfinder)

Every `invalid_field` rejection from `eg write observation`, `command-evidence`,
`artifact`, `verification`, `decision` and `failure`, and from the MCP
`record_observation`, `record_decision` and `record_failure` tools, carries an additive `expected`
field naming the accepted shape: an RFC 3339 example, a `[0.0, 1.0]` range, the
closed vocabulary (`one of: pass, fail, …`, built from the same constant the
validator checks), a size ceiling, or the conditional rule (`no exit code
unless failure_kind is command_failure or patch_invalid`). Code, field, exit
code `1`, the empty stdout and the `missing_field` envelope are unchanged
byte for byte; the CLI appends `, "expected":"…"` to the shipped
`{"code":"invalid_field", "field":"…"}` line, and the MCP `message` reads
`<field> is invalid: expected <shape>`. `expected` is static text and never
echoes the rejected value. Core: `ProvenanceError::invalid(field, expected)`
and `ProvenanceError::to_json` in `src/evidence.rs`, so a new rejection cannot
compile without a remedy. Tests: `tests/integration/write_error_remedy.rs`
(19 CLI modes) and `tests/integration/mcp_record_observation.rs`.

## Importers, daemon, store

### `eg import-claude-code` command runs are agent memory (#591)

`eg import-claude-code` mints one `CommandRun` per `Bash` tool call that has a
result, under an `agent_memory:v1:` id (like the Codex, traj and Antigravity
importers), never `verification:v1:`. A transcript `CommandRun` is the agent's
own report that some command exited: before #591 it lived in the verification
domain, so a zero exit from `echo hello` passed the trust gate's domain check and
could certify the agent's own claim (`eg query memory --verified-only`,
`agent_verified`, `eg query session` `verification_status: verified`). The
`ToolCall` keeps its `PRODUCED_EVIDENCE` edge and `produced_evidence_id`; the
daemon and ingest validators accept an `agent_memory:v1:` target for that label
only when it is a `CommandRun`. A transcript test command (`cargo test`, …) still
earns a pass only through the importer's separate verification-domain
`Verification` record. The `CommandRun` ID changed, so a store holding an earlier
import keeps the old verification-domain record until that session is forgotten
(`eg forget`) or the store is rebuilt; re-import into a fresh store.

### `eg import github` review-state history (#336)

`eg import github <owner>/<repo>` preserves review-state HISTORY so a dismissal
never erases an approval (issue #336). For each PR whose `/pulls` list entry
changed — the SAME `pulls_changed` trigger that drives the per-PR review
summaries — the importer also fetches `GET /repos/{o}/{r}/issues/{n}/timeline`,
filtered to the closed transition kinds `{review_dismissed, review_requested,
review_request_removed}` (every other timeline kind skipped), and mints one
append-only `ReviewStateTransition` node per event. A `review_dismissed` event
also mints a `TRANSITIONS_REVIEW` edge (ReviewStateTransition → Review) to the
dismissed review, reconstructed from `dismissed_review.review_id`, on a
resolve-or-diagnose ladder (mirrors #334's `REVIEWS_COMMIT`): the edge is minted
only when that review is present in this run's reviews; an absent review (GitHub
omitted it — deleted account / very old review) yields a
`github_dismissed_review_absent` `Diagnostic` instead of a dangling edge, with the
transition node still emitted. `review_requested`/`review_request_removed` stand
alone with no edge. Each
transition is keyed on the timeline event's OWN server-native id
(`project_stable_id(["project","ReviewStateTransition", repo, number,
"timeline:<event_id>"])`), so it NEVER participates in the parent `Review`'s
identity and is byte-stable across re-imports. Epistemic contract:
`Review.review_state` stays a **last-write-wins current-state summary** (a
dismissal overwrites `approved`→`dismissed` under the same record id); the
transitions are the **history**. A consumer needing "review state as of T" (e.g.
#339 review-coverage evaluated retroactively) MUST join the transitions, not read
the summary field. Trust class `project_state`. Raw timeline text never enters the
graph: the dismissal message is redacted via `redact_lines` into a `body_handle`;
event kind, actor login, timestamps, and target review id are plaintext. A
KNOWN-kind event that cannot be turned into a citable transition (no actor, no
event id, or a dismissal with no `dismissed_review`) emits a
`github_timeline_event_unparseable` `Diagnostic`, never a silent drop. The state
file schema bumps 4→5 (new `timeline_event:<id>` resource-hash keys + timeline
ETag entries), migrate-not-discard from v2/v3/v4. Deterministic, byte-stable,
pull-only, per-named-repo — no polling, no webhooks. See
`docs/cli/github-import.md`, `docs/schema/import-github.md` §1/§6/§8/§9, and
`docs/schema/project-graph.md`.

### Auto-refresh: history catch-up and `eg refresh --watch` (ADR 0012)

`eg refresh` appends the commits since the store's `HistoryReplayTip` to the
history after refreshing the tree, resuming from `<data-dir>/history-frontier.jsonl`
(kept by a full-history `eg init` and by each catch-up) and ingesting only the
lines the frontier lacks. The report's `history.status` is a stable code:
`advanced`, `bootstrapped`, `current`, `no_history`, `bounded_history`
(a windowed store behind `HEAD`; `message` names the `eg init` remedy, #676), `diverged`,
`skipped_encrypted_store`, `not_requested`, `head_unchanged`, `failed`. A
caught-up store converges with a fresh `eg init` (`already_current`, exit 3).
A tip that is not an ancestor of `HEAD` is `diverged`, never a silent full
replay. `--no-history` keeps the tree-only refresh. `failed` exits 1 after the
tree refresh is written.

`eg refresh --watch` polls `HEAD` plus the changed tracked files' status, size
and mtime (read-only `git status`, untracked/ignored/store paths excluded) and
runs one refresh once a change has settled for `--settle-polls` polls. A
settled signature equal to the last refreshed one never refreshes again; a
failed refresh forgets that baseline (it may have written) and retries after
1, 2, 4, … polls, at most 32. Index-hidden (`assume-unchanged` /
`skip-worktree`) source files are stat'ed too. The catch-up writes the new
`HistoryReplayTip` last, so a partial failure is retried, never answered
`current`. These rules are a
pure state machine (`src/refresh_watch.rs`) model checked over every
observation sequence of length 1..=7. Each refresh takes the write lease for
that refresh only. Ctrl-C/SIGTERM stop after the refresh in progress. Exit 2:
`no_prior_scan`, `repository_identity_mismatch`, `not_a_git_repository`,
`watch_requires_repository_root` (a subdirectory scan walks untracked files
the tracked-only probe cannot see).
On a dirty tree, a refresh whose catch-up wrote history (or a cold refresh),
and `eg init`, replay the HEAD commit alone (`incremental::replay_head_state`,
bounded to one commit) and tombstone every HEAD record of a tree-shaped
kind (`NodeKind::is_working_tree_scan_kind`, exhaustive) that the working
tree no longer produces: a symbol a commit added and an uncommitted edit
removed answers `status: deleted`, not live (`head_stale_retired_records`;
`incremental::head_stale_tombstones`). History-only records and the
`Repository` node are never retired; commit-pinned reads are unchanged.
A repeated `eg init` tombstones the live working-tree records its scan no
longer produces (`incremental::live_working_tree_ids` /
`stale_working_tree_tombstones`, the cold-refresh rule) and deletes the data
directory's file cache, so renamed code is never answered as live (#676).
In the embedded store only a later current-state write supersedes a tombstone;
a commit observation of the same ID does not, so replaying history after a
deletion never revives a deleted edge, and a stored observation of a retired
ID is not written again (#714). An eviction tombstone (`eg forget-repo`) hides
commit observations too, so a later one of those still supersedes it.
Tests: `refresh_watch::tests::*`, `incremental::tests::head_stale_*`,
`tests/integration/refresh_watch.rs`. See `docs/cli/refresh.md` and ADR 0012.

### Rescan and refresh convergence (#553)

The embedded sink's unchanged check (issue #130) compares records in their
convergence form (`GraphRecord::convergence_form`): `producer.producer_started_at`
cleared, and a node's `valid_time` cleared when its `valid_time_source` is
`inferred_from_transaction_time`. So a rescan + ingest, or an `eg refresh`, of an
unchanged tree re-versions only the per-scan snapshot nodes (`Repository`,
`ScanCoverage`), plus any node whose stable ID one scan emits more than once with
different content. Before this it re-versioned every node: the store grew by one
version per node per refresh. An unchanged node's current version keeps the
`valid_time` of its first write, so `--as-of` / `--tx-as-of` time handles on
current-tree rows read "recorded since first seen". A committer-date or agent-set
`valid_time` is compared exactly. A project node's `transaction_time`, the instant
of its import, is cleared too (#639), so importing an unchanged project file again
adds no row. Tests: `reingest_noop::rescan_of_unchanged_tree_converges`,
`reingest_noop::noop_refresh_converges`, `ir::convergence_form_tests`. Baseline:
`docs/perf/refresh-convergence-baselines.md`. See `docs/cli/ingest.md` and
`docs/cli/refresh.md`.

### Embedded store write locking (#200)

Embedded store write locking (issue #200):

Every embedded write open takes the OS-level exclusive store lease (`egregored.lock`),
shared with the daemon, so one data dir has exactly one live writer at a time. A second
concurrent writer — embedded peer or live daemon — is refused before any write with the
structured `store_contended` error naming the remedy (route concurrent writers through
`eg daemon start` + `--adapter daemon`, or retry after the current writer releases the
store). `eg ingest --adapter embedded` additionally prints the machine-readable
`{"ok": false, "error": {...}}` envelope on stdout. Read-only commands never take the
write lease; strictly read-only audits read a throwaway snapshot copy. See
`docs/cli/embedded-concurrency.md`.

### Daemon start failures (#668)

`eg daemon start` watches the `daemon run` process it spawns. If that process exits, the
start fails at once (exit 1) with `daemon_start_failed` and the daemon's own error; if it
is still running after 10 s without answering, the start fails with
`daemon_start_timed_out` and leaves the process alone. See `docs/cli/daemon-start.md`.

### Daemon operational status (#61)

Daemon operational status (issue #61): `eg daemon status` / `GET /v1/status`
extends the machine-readable payload with `jobs_by_state` (job counts by the
closed `{queued, running, completed, failed}` set — a job's free-string status
canonicalizes into one bucket, unknown/`queued` → `queued`, and the counts sum to
the scalar `jobs`), `oldest_active_job` (`start_time_unix_ms` + `age_ms` over
queued/running jobs; `null` when none active), and `error_counts` — process-
lifetime monotonic counters for four classes: `retryable_overload` (`queue_full`,
counted at the single write-admission reject site so background job-path
rejections count too), `timeout` (`query_timeout`), `auth` (`unauthorized`), and
`schema_validation` (`unknown_schema_version`). The existing `pressure` block
(#45) and scalar fields are unchanged; a status read is strictly read-only and
never mutates jobs or counters. Issue #639 adds `pressure.oldest_pending` (the
admission time and age of the oldest pending write) and `write_stages` (count and
last/max/total ms of `queue_wait`, `validate`, `receipt`, `ingest` and
`index_persist`). A write request waits for its result at most `wait_ms` (default
25 s, below the client's own timeout): a write the worker has not started by then is
given up as `429 queue_full` with nothing written, and one that runs answers
`504 write_pending` and may still commit. A receipt is appended to a
journal instead of rewriting every receipt (`docs/schema/daemon-runtime.md` §2),
and a committed receipt is dropped after 24 hours (ADR 0023): a later retry is a
new write. The daemon serves at most
`write_queue_capacity` + 64 connections at once. Every field is a count/age/timestamp/code — safe
to paste into an issue. Use `/v1/health` for liveness, `eg daemon status` for
operational triage. See `docs/cli/daemon-status.md` and
`docs/schema/daemon-api.md`.

### Binaries

The primary binary is `egregore`; `eg` is also built as a short CLI alias.

### AletheiaDB 0.3.0 and 0.2.0 upgrades

Egregore links **`AletheiaDB` 0.3.0** (up from 0.2.0). A 0.2.0-era store opens in place
with no WAL drain; do NOT downgrade after 0.3.0 has written (its `AbortTx` WAL record and
ADR-0061 structural versions are unreadable to 0.2.0). Its `embed_anything` 0.7 dependency
pulls `hf-xet`, whose 1.7+ line needs `sysinfo` 0.39 (Rust 1.95, above the 1.94.1 pin), so
`Cargo.lock` pins `hf-xet`/`xet-*` to 1.6.0 — keep that pin until the toolchain is bumped.
`embed_anything` 0.7 also moved to `hf-hub` 1.x, which asks the Hub BEFORE the cache for a
symbolic revision and treats a 401/404 as fatal — breaking every staged `local/<slug>` model
(`eg re-embed --model <dir>`, `--embed-model <dir>`) whenever huggingface.co is reachable. Every
`EmbedderBuilder` load therefore passes `.revision(reembed::cached_hub_revision(id))`: a cached
model loads at its 40-hex commit snapshot with ZERO network traffic, staged directories are
filed under a deterministic 40-hex revision, and `hf_hub_cache_dir` follows `hf-hub` 1.x's
cache-root order. Any new model-load site must do the same.
The 0.3.0 capability Egregore uses is the history-rebuilt temporal vector index (`eg query
semantic --tx-as-of`, above); everything else in 0.3.0 is inert for Egregore. See
`docs/cli/store-upgrade.md`.

The earlier **`AletheiaDB` 0.2.0** upgrade (up from 0.1.1) was a storage-substrate
change only: record IDs, schema versions, the JSONL contract, query output, and determinism
are all unaffected, and a graph exported before the upgrade re-ingests byte-identically after
it. Two operator-visible effects:

- **String-interner headroom, 100k → 10M (issue #439).** 0.1.1 hardcoded a process-global
  interner cap of `100_000`, and an overflow made its background persist retry forever, the
  observed "ingest hangs" symptom. 0.2.0 raised the cap and removed the retry loop. Since the
  0.6.0 upgrade there is no cap at all: Egregore refuses no graph for its size. See
  `docs/cli/ingest.md`.
- **Pre-v13 WAL-tail refusal.** 0.2.0 REFUSES to open a data dir holding an unreplayed
  pre-v13 write-ahead-log tail — reachable only when a 0.1.x-linked `eg` was hard-killed
  before draining. This is fail-closed, not corruption (0.1.x wrote WAL labels as
  process-local interner ids that 0.2.0 would resolve to unrelated strings); the failed open
  modifies nothing. `classify_open_error` re-frames it in Egregore terms — names the data dir,
  states nothing was modified, gives the remedy (re-open once with the previous `eg` build to
  drain, else re-ingest into a FRESH `--data-dir`), and preserves the upstream detail. There
  is no in-place repair and no backup/restore off-ramp (`.albk` did not exist in 0.1.x). Only
  0.1.x-era directories are exposed; 0.2.0 writes string-labelled WAL segments that replay
  correctly after a hard kill. See `docs/cli/store-upgrade.md`.

0.2.0's other new opt-in subsystems (namespaces, property indexes, changefeed, encryption,
replication, multi-tenancy) are INERT — none is enabled. SCHEMA CONSTRAINTS are the one
exception: still OFF by default and never declared by any write path, but an operator can now
evaluate and declare them via `eg audit schema-constraints` (issue #486, above).

## Change risk (ADR 0021)

`eg risk [repo] [--range BASE..HEAD] [--graph base.jsonl]` says how closely to
review a change. The `score` is the share of past first-parent changes that added
fewer production lines; under 20 past changes it is `null`. The graph of the base
commit gives reasons (`public_item_removed`, `public_item_changed`,
`widely_called`) and tests to run, and never feeds the score. A changed package
whose library is not at `src/lib.rs` is the unknown `public_api_not_checked` (#737). `[[risk.rule]]`
entries, the scan scope and the identity override come from `egregore.toml` at the
base, so a change cannot relax its own rules; editing them is itself a reason
(`risk_rules_changed`). Levels, first match wins: `high`, `unknown`, `elevated`,
`low`. A missing input never lowers the level. Exit 0 for every level; refusals
are `malformed_range` (1) and `not_a_git_repo`, `unborn_head`, `missing_commit`,
`no_merge_base` (2). The base is scanned from Git objects in a private directory;
nothing in the repository is written. Rule matches cite places, never line text.
See `docs/cli/risk.md`.

## Served index and its lanes (ADR 0008)

`eg query blast-radius <handle>` / `--range BASE..HEAD` composes the existing
lanes into one blast-radius answer (ADR 0008): `change-impact` code leads to
`--depth` (default 2, max 5), the tests that reach an anchor plus the anchor
symbols no test reaches, in-flight tasks whose `task-overlap` footprint meets
the radius (`no_project_data` without tasks), prior failures, and
`ErrorSignature` rows whose `resolved`/`path_only` frames land in the radius.
Range mode anchors on the symbols the range changed (else its added/modified
files). The CLI and the MCP `blast_radius` tool share one renderer, so their
answers agree byte for byte. Over a delta-encoded history store both read the
head view (`src/current_view.rs`), with the files and symbols of a `--range`
and of the builds that spans name in front of it. The daemon rebuilds that
view from the part of the store that a tool reads, and `symbol_at` rebuilds the
versions of its symbol at the commit or instant it names. Rows are leads, never proof of breakage. See
`docs/cli/blast-radius.md`.

`eg mcp --repo-path <dir>` names the working tree a tool's freshness verdict
reads when the call passes no `repo_path` (precedence: `eg serve`'s pinned
tree, then the call's argument, then `--repo-path`, then the server's current
directory). Agent hosts spawn MCP servers from their own working directory, so
without the flag a store built from the current clean checkout answered
`unknown` or a false `stale_head` through every documented registration (0/6
host spawns); the copy-paste configs in `docs/cli/mcp.md` pass it and
`tests/integration/onramp_mcp_registration.rs` reads them from the doc.
Additive: omitting the flag keeps the current-directory default.

`eg serve` serves the `eg mcp` tools over streamable HTTP for a fleet of
agents (ADR 0008): `/mcp` needs `Authorization: Bearer $EGREGORE_SERVE_TOKEN`
(32+ chars, env only, refused at start otherwise; 401 before any tool),
`/health` answers without a token, and the store, freshness working tree and
allowed `Host` values are pinned by flags, never by tool arguments. A write
needs `Egregore-Author: agent=<name>; session=<id>`, which replaces the call's
own agent/session arguments (`author_required` / `author_malformed` otherwise).
Stateless, JSON responses. `POST /feed/code` (serve token) clones or
fetches a named repository into `--feeds-dir`, replays it with
`scan-history --resume-from`, and sends only the new JSONL lines to the
daemon; `GET /feed/status` reports the last run per repository. A code
feed run is bounded (#533): the full history replays by default, as `eg init`;
with `--feed-max-commits` or a request's `max_commits` (which narrows, never
widens: `invalid_max_commits`) a longer history replays its newest N commits
and reports `history_window`, and later runs extend that window
(`scan-history --resume-from … --extend-window`) instead of sliding it. A step
that the host cannot hold fails with `feed_memory_exceeded` before it is sent. Every `eg` child is killed past `--feed-max-rss-mib`
(default 4096) or `--feed-timeout-secs` (default 1800), failing the run with
`error_code` `feed_memory_exceeded` / `feed_timed_out` (a limit hit on a
resume never falls back to a full replay). A run moves in steps of
`--feed-step-commits` (default 100): a new clone deepens in steps, with three
tries each, and the replay builds its frontier in steps that each send and
keep their progress; a run that reaches `--feed-timeout-secs` stops between
steps and reports `history_progress`, and the next run goes on. The git
credential travels in `GIT_CONFIG_*` env only. `POST /feed/github` runs `eg
import github` against the API base zerg names (token in `GH_TOKEN` only).
The data feeds `POST /feed/runs` (`littleguy-run/1`), `/feed/board`
(`board-post/1`), `/feed/project` (local project JSONL) and
`/feed/logs?agent=<name>` (`scan-logs` under `littleguy/<agent>`) write
one batch each, all or nothing, one daemon call per record domain (the
daemon `log` ingest domain is new). A domain over 20,000 records or 8 MiB,
or with two revisions of one record, goes in several requests that keep
revisions in order and named records first (issue #515; "The data feeds"
in `docs/cli/serve.md`); the GitHub feed shares that split. `eg import littleguy-runs` and `eg
import board` read the two new formats offline. See `docs/cli/serve.md`,
`docs/schema/littleguy-run.md` and `docs/schema/board-post.md`.
`POST /feed/spans?repo=<owner>/<name>` and `eg import span-rollups
--repo` read `span-rollup/1` hourly span rollups (ADR
spans-in-the-index): one `SpanSignature` per signature and one
`SpanBucket` per signature and hour, in the `log` domain, with a
log-scale latency histogram so percentiles merge across hours. The
repository id is the one the code feed writes for the same pick. A bad
line fails the whole batch. Trust class `runtime_observation`. See
`docs/schema/span-rollup.md`.
`resolve-frames` runs the frame ladder for each `SpanSignature` code location
as frame 0, inside the repository of the span, at its revision when the store
holds it (`pinned`), else HEAD-anchored (`revision_unpinned`); a span of an
absent repository is `unresolved` (`repository_absent`). `blast_radius` runs
the same ladder when it answers and adds span rows to `runtime`, each with a
168-hour window that ends at the newest bucket hour in the store: count,
errors, a fixed-point `error_rate` and `p95_us_at_most` from merged
histograms (within a factor of two). See `docs/cli/resolve-frames.md` and
`docs/cli/blast-radius.md`.
`eg query hot-paths` lists span signatures by merged-histogram p95, error
rate (compared as fractions) or count over a window that ends at the newest
bucket hour, or compares two releases (`--range BASE..HEAD`), matching a
HEAD signature to the BASE one that ran the same symbol. Typed absence:
`no_spans` and `unknown_revision` exit 2; `no_resolved_spans` and
`no_rows_in_window` are diagnostics. See `docs/cli/hot-paths.md`.
On a Sprite, `eg serve` and the daemon hold a Sprite task (`eg-serve`,
`egd`) while a feed run, an ingest job, or a call past one second runs, so
the Sprite never pauses mid-work; a host without `/.sprite/api.sock` holds
nothing. See "Keeping the Sprite awake" in `docs/cli/serve.md`.
SIGTERM and Ctrl-C stop both cleanly (exit 0): `eg serve` drains for 5
seconds, and the daemon stops as on `eg daemon stop`. Each logs its start,
its stop and the reason to stderr as `service_start`, `service_stopping` and
`service_stop`, and the start line says how the last run ended (`last_run`:
`none`, `clean`, `failed`, `unclean` with `last_phase` and `same_boot`, or
`unknown`). See "Stops and starts in the log" in `docs/cli/serve.md`.
`eg serve --engine` needs no daemon: it opens a store of the new layout itself
(`src/engine/service.rs`), the feeds write to it and every tool asks it, also
`query`, which takes Cypher or AQL. It refuses a store of the daemon. `--embed`
(with `--engine` only) makes the vectors of `search_code`. The GitHub token of a
request goes to the API base of that request only, and a token of the host never
does. See "One service" in `docs/cli/serve.md` and `docs/schema/tools.md`.
`GET /v1/records` streams its answer from a compressed copy, so a read of a
store of 765,000 records peaks at 5.5 GiB over both processes, where it was
killed past 13 GiB. Over a daemon without their verbs, `browse_nodes` and
`node_neighbors` read it on each call and keep nothing. See "Memory of a large
store" in `docs/cli/serve.md`.
`eg serve` and `eg mcp` run each tool call on the blocking thread pool,
at most four at once (`MAX_CONCURRENT_TOOL_CALLS`), so a slow call never
stops `/health` or another request: before, a tool ran on an async worker,
and on a Sprite a few slow calls left `/health` and `search_code` with no
answer for 120 seconds. Read tools reuse the records of their last read
while the daemon's `store_generation` (`GET /v1/status`, moved after each
write is visible) stays the same, and read again after a write, so answers
stay those of the current store. `search_code` asks `GET /v1/semantic-index`
first. On a store with no vectors (a fed store) it asks the `code_search` verb,
which a daemon started with `--embed` answers from vectors in its memory
(`docs/adr/vectors-beside-the-store.md`); without that flag the answer is
`missing_semantic_index`. The client loads no embedding model for either. See "Slow calls
and `/health`" and "Reads between writes" in `docs/cli/serve.md`.
The daemon holds its store lock for a full read at most once between two
writes: `GET /v1/records` and the query verbs share a snapshot kept under
`store_generation`. A write no longer reads the whole store: semantic
validation reads it only for a semantic drift node, an evidence link by
record ID reads only the versions of its target and the commits, every other
evidence link and retraction of a batch shares one read, the shared-store check finds
`Repository` nodes through the label index and non-codegraph edges through
the edge index, and the index persist is deferred to a quiet queue (2 s),
at most 30 s, and daemon stop, once one write in 40 (at most 20,000) is not
persisted. A 7-record write to a 143,000-record store
went from 4.5 s to 0.4 s. `DaemonClient` waits out `queue_full` for up to
30 s (`QUEUE_FULL_RETRY_BUDGET`) before the 429 reaches a feed caller, and
`eg query semantic --daemon` answers a store with no vector index (exit 2)
before it loads a model. See "What a write costs the worker" in
`docs/schema/daemon-api.md`.
Two minutes after their last use, `eg serve`, `eg mcp` and the daemon drop the
copies of the store that they keep between calls, and on x86-64 Linux the
binaries return freed memory to the system while idle (ADR 0022). An answer
does not change; the first call after such a pause reads the store again. See
"Memory at rest" in `docs/cli/serve.md`.
The daemon answers `symbol_context`, `task_evidence`, `failure_history`,
`store_freshness`, the stamp of `search_code`, `inspect_store`, `symbol_at`
(but not `tx_as_of`), `hot_paths`, `browse_nodes`, `node_neighbors` and
`blast_radius` itself (ADR 0024): it walks the stored edges from what the call names, reads only the
records that the answer can need, and runs the same renderer over them, so the
answer is the one a full read gives. A store in which two repositories share a
commit is read whole, except for the two tools of the explorer. One read of more than 50,000 records runs at a time.
What the freshness stamp reads is kept until the next write, so a burst of
`search_code` calls reads it once. `symbol_context` and `failure_history` read
the corpus that `eg query context` and `eg query failures` read by default, one
version per live ID at `HEAD` (issue #756).

A handle to deleted code is a miss in `eg query context`, `eg query failures`
and those two tools, and the refusal says so: `error.deleted` has one row per
deleted record with its last path, span and commit, `status: "deleted"` and the
`deletion` object of `eg query symbol`. It covers symbols, files (`failures`)
and code that `eg refresh` retired, by name, path, record ID or `file:span`
candidate. The codes and exit codes are as before. `--all-history` marks
nothing, and an evicted repository is never named. The rows come from
`query::deleted_code_of_handle`. Tests: `tests/integration/mcp_head_view.rs`.

`eg write decision` (and the MCP `record_decision` tool) records a
live-authored `Decision` (decision, rationale, scope, confidence, evidence
targets) into the agent-memory domain, with the provenance contract of
`eg write observation`; scope is part of the record ID. The MCP
`record_failure` tool wraps `eg write failure`. Both write tools stamp the
MCP producer and, under `eg serve`, take the author from the
`Egregore-Author` header (ADR 0008). See `docs/cli/write-decision.md`.

`eg query transitive-callers <handle>` walks the transitive inbound `CALLS`/`REFERENCES`
closure of a symbol (record ID or exact name) up to `--max-depth` (default 5) and returns
every reachable symbol with its hop distance and one concrete shortest connecting call path
of record-ID/edge-label handles. Cycles terminate deterministically (each symbol reported
once, shortest path); reaching the bound emits a truncation diagnostic counting dropped
frontier nodes per depth. Call-resolution labels (issues #152/#134) propagate along paths:
each row carries the weakest resolution on its chain. Ambiguous names exit 1 listing all
candidate record IDs; `--at`/`--as-of` walk a single-commit history view. Over a
`scan-history` store the default corpus is now HEAD-anchored (records current at each
repository's stamped HEAD); `--all-history` opts into the union of all commit snapshots (the
pre-#427 default) and `--at-head` forces head — mutually exclusive with each other and with
`--at`/`--as-of` (exit 1 `unsupported_combination`), and the envelope discloses
`corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (issue #427; see
`docs/cli/corpus-modes.md`). Output is
newline-delimited JSON (summary envelope line, then one row per line), byte-identical across
runs. Rows are reachability leads, never proof of breakage. See
`docs/cli/transitive-callers.md`.

`eg query transitive-callees <handle>` is the outbound mirror of transitive-callers: it walks
the transitive outbound `CALLS`/`IMPLEMENTS`/`IMPORTS`/`REFERENCES` closure of a symbol
(record ID or exact name) up to `--max-depth` (default 5) and returns every reachable node
with its hop distance and one concrete shortest connecting dependency path of
record-ID/edge-label handles running from the anchor out to the node. The `--max-depth=1`
reachable-plus-unresolved result is exactly the `eg query deps` (#123) direct dependency set,
so it carries #123's explicit `unresolved` category: an outbound edge whose target is a
Diagnostic marker, an `unresolved` call, or a missing record is reported there — never
silently dropped and never counted as reachable. Cycles terminate deterministically (each
node reported once, shortest path); reaching the bound emits a truncation diagnostic counting
dropped frontier nodes per depth. Call-resolution labels (issues #152/#134) propagate along
paths: each row carries the weakest resolution on its chain. Ambiguous names exit 1 listing
all candidate record IDs; `--at`/`--as-of` walk a single-commit history view. Over a
`scan-history` store the default corpus is now HEAD-anchored (records current at each
repository's stamped HEAD); `--all-history` opts into the union of all commit snapshots (the
pre-#427 default) and `--at-head` forces head — mutually exclusive with each other and with
`--at`/`--as-of` (exit 1 `unsupported_combination`), and the envelope discloses
`corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (issue #427; see
`docs/cli/corpus-modes.md`). Output is
newline-delimited JSON (summary envelope line, then reachable rows, then unresolved rows),
byte-identical across runs. Rows are reachability leads, never proof of breakage or runtime
behavior. See `docs/cli/transitive-callees.md`.

`eg query path <from> <to>` traces the directed shortest call path between two symbols
(record ID or exact name) and returns one concrete, citable witness: a summary envelope
line followed by one line per hop, each hop citing the from/to `record_id`, `name`, `kind`,
`repo_relative_path`, and `span` plus the `CALLS` edge handle, `resolution`, and
`confidence`. The walk is a directed BFS over `resolved` CALLS edges ONLY — the outbound
call direction — so ambiguous/unresolved CALLS edges (issues #152/#134) and every other
label (`REFERENCES`/`MENTIONS`/`IMPORTS`/`IMPLEMENTS`/containment) are excluded; the
always-present disclaimer states this and that the witness is a reachability LEAD, never
proof of runtime control flow, and a `no_path` verdict is not proof of non-reachability.
Direction is honored (`path A B` and `path B A` are distinct queries); `A == B` is a
trivial `path_found` zero-hop path. Selection is deterministic and byte-stable: among
minimum-hop paths, each node keeps the discovery edge with the lexicographically smallest
`(source_record_id, edge_record_id)` pair as its parent pointer, and the witness is
reconstructed by following those pointers. Both endpoints resolve independently; an
ambiguous name exits 1 listing all candidate record IDs (the `endpoint` field names which
side failed), an unknown/stale endpoint exits 2 (`no_match`/`stale_handle`), and both
endpoints resolving with no directed path is an explicit `no_path` verdict at exit 2.
`--at`/`--as-of` trace a single-commit history view (mutually exclusive). BREAKING CHANGE
(issue #427): with neither selector nor a corpus flag, a scan-history graph/store now defaults
to the HEAD-anchored corpus (records current at each repository's stamped HEAD), so an edge
removed before HEAD yields `no_path` instead of `path_found`. This flips the pre-#427 default,
which read the UNION of all commit snapshots; `--all-history` restores that union and
`--at-head` forces head — mutually exclusive with each other and with `--at`/`--as-of` (exit 1
`unsupported_combination`), matching `deps`/`transitive-callers`/`transitive-callees`. The
envelope discloses `corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (see
`docs/cli/corpus-modes.md`). Read-only over
`--graph`/`--data-dir`, redaction-safe (record IDs, names, paths, spans only), with a
`--format text` mode. See `docs/cli/path.md`.

`eg query deps <handle>` returns the direct outbound dependencies of a symbol (record ID or
exact name) — its `CALLS`/`IMPLEMENTS`/`IMPORTS`/`REFERENCES` neighbors — each labeled with
the edge type that produced it and carrying a stable record ID, repo-relative file/span
handle, and any `CALLS` resolution status (issues #152/#134). Unresolved targets (a call
with no in-repo definition, or a missing target record) are an explicit `unresolved`
category with a stable reason, never silently dropped. Ambiguous names exit 1 listing all
candidate record IDs; `--at`/`--as-of` return the dependency set at a single-commit history
view. Over a `scan-history` store the default corpus is now HEAD-anchored (records current at
each repository's stamped HEAD, so a dependency removed before HEAD is excluded); `--all-history`
opts into the union of all commit snapshots (the pre-#427 default) and `--at-head` forces head
— mutually exclusive with each other and with `--at`/`--as-of` (exit 1
`unsupported_combination`), and the envelope discloses
`corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (issue #427; see
`docs/cli/corpus-modes.md`). Output is newline-delimited JSON (summary envelope line, then one row per line),
byte-identical across runs, with a `--format text` mode. Rows are dependency leads, never
proof of runtime behavior. See `docs/cli/deps.md`.

`eg query who-imports <module-path>` lists the files that import a `::`-separated module
path (`serde`, `foo::bar`, `crate::query::liveness`) — a read-only lookup over the
extractor-minted `Import` nodes, adding no inbound `IMPORTS` edge and bumping no schema.
Matching is SEGMENT-AWARE PREFIX: an import matches iff the query segments equal the
import's first N segments, so `foo::bar` matches `foo::bar::Baz` and `foo::bar` but never
`foo::barbell`. Each import's path text is first reduced to its module prefix — a trailing
` as <alias>` is stripped, a group `a::b::{C, D}` and a glob `a::b::*` reduce to `a::b`.
Because only real `Import` nodes are consulted, a doc-comment or string mention of the path
produces NO match (the precision win over grep). By default a `crate::`-relative import and an
absolute `<crate>::` import are DISTINCT (and a leading `self`/`super` is matched literally);
pass `--crate <name>` to
rewrite a leading `crate::` in BOTH the query and imports to `<name>::` so the two forms
unify — caller-supplied ground truth, never guessed. Issue #117 gave the graph an owning-package
attribution, but this lane deliberately does NOT consume it: containment-derived ownership is not
the crate-path prefix a `use` resolves against, so `--crate` stays caller-supplied. A leading
`pub`/visibility + `use` (or
bare `use`) keyword prefix the extractor leaves on a re-export node's `name`
(`pub use crate::internal::Widget`) is stripped before matching, so `crate::…` re-export sites
are found (issue #449). Liveness follows the shared
latest-write-wins `Liveness` gate so `--graph` and `--data-dir` agree on tombstoned/revived
imports. This slice has no `--at`/`--as-of`. BREAKING CHANGE (issue #427): over a
`scan-history` graph the lane now defaults to the HEAD-anchored corpus (imports current at each
repository's stamped HEAD), flipping the pre-#427 default that read the UNION of all commit
snapshots (history replay never tombstones a later-removed import, so under the old default an
import present only in an early commit was still returned); `--all-history` restores that union
and `--at-head` forces head — mutually exclusive (exit 1 `unsupported_combination`), and the
envelope discloses `corpus_mode`/`corpus_mode_source`/`corpus_disclaimer` (see
`docs/cli/corpus-modes.md`), mirroring `deps`/`path`. Over a `scan` (current-tree) graph the
answer is current state directly. Output is a deterministic NDJSON envelope (`query_path`, optional `crate_name`,
`total_importers`, disclaimer) then one `source_fact` row per importer carrying a stable
`record_id` + repo-relative `repo_relative_path`/`span` + the raw `import_path`; sorted by
path, start line, then record ID and byte-identical across runs and across `--graph` vs
`--data-dir`. Exit 0 on a match, exit 2 (`no_match`) for a well-formed query with zero
importers, exit 1 (`malformed_module_path`) for an empty/leading-or-trailing-`::`/empty-
interior-segment/whitespace-bearing path. Rows are import-site leads, never proof the
imported item is used. See `docs/cli/who-imports.md`.

`eg query drift-reach` ranks semantically drifted symbols by how many callers
their drift can reach: `reach_weight = max_drift_score × transitive_caller_count`,
joining the `SemanticDrift` records `eg query drift` ranks with the inbound
`CALLS`/`REFERENCES` walk `eg query transitive-callers` performs (reused, not
re-derived), and lists the nearest callers to re-test first. Drift records are
read from the whole store (they anchor to past commit pairs); the caller walk
is HEAD-anchored by default over a `scan-history` store (`--all-history` /
`--at-head`, issue #427). A drift whose target is not live in the walk corpus is
listed under `absent_targets`, never ranked with a fabricated zero; non-finite
or negative scores are skipped and listed; every caller is tallied under the
weakest call resolution on its path. Exit 0 answer, 1 bad option, 2 `no_drift`.
No `eg` command writes `SemanticDrift` records (issue #675): this lane and `eg query
drift` answer only over an external producer's records, and both exit-2 messages say so.
Rows are re-test prioritization leads, never proof of breakage. Read-only,
byte-identical across runs and across `--graph`/`--data-dir`. See
`docs/cli/drift-reach.md`.

`eg query load-bearing` ranks files by how much of the codebase rests on them:
`load = lines × fan_in_files`, joining the size every `File` node's span
already carries with the cross-file code-dependency edges (`CALLS`,
`REFERENCES`, `IMPLEMENTS`, `CONSTRUCTS`, `REGISTERS_ROUTE`, `IMPORTS`,
`MENTIONS`; an exhaustive `EdgeLabel` match). Fan-in counts distinct other
files of the same repository; intra-file edges never count, and an edge whose
`resolution` is `ambiguous`/`unresolved`/`unresolved_dispatch` is tallied in
`skipped_unresolved_edges` instead of inflating fan-in. `--by` ranks by
`lines`, `bytes`, `symbols` or `fan-in`; ties break on path, then record ID.
A `File` with no span is counted in `files_without_span`, never ranked as
zero. HEAD-anchored by default over a `scan-history` store, collapsing to the
HEAD-stamped version of each ID (`--all-history` / `--at-head`, issue #427).
Exit 0 answer, 1 `invalid_limit` / `unsupported_combination`, 2 `no_match`.
Answers the self-orientation probe's "which files are largest" miss (#532).
Rows are orientation leads, never proof of breakage. Read-only, byte-identical
across runs and across `--graph`/`--data-dir`. See `docs/cli/load-bearing.md`.

`eg query stability` computes Robert C. Martin's package metrics per file
from the same counted, resolved, same-repository cross-file edges as
`load-bearing` (an exhaustive `EdgeLabel` match, ambiguous/unresolved edges
tallied in `skipped_unresolved_edges`): Ca (`fan_in_files`), Ce
(`fan_out_files`), instability `I = Ce / (Ca + Ce)`, abstractness `A` =
abstract / all type symbols by `symbol_kind` (`trait`, `interface` abstract;
`struct`, `enum`, `union`, `class` concrete; `A = 0` with
`abstractness_basis: "no_types"` when a file defines none), distance
`D = |A + I - 1|` and a zone (`pain`, `uselessness`, `main_sequence`,
`isolated`; `--zone-distance`, default 500 per-mille, inclusive). Every
ratio is integer per-mille rounded half up: no float reaches the wire. SDP
violations list each `from -> to` file pair with `I(to) > I(from)`, gap
descending. Test-role files and test-role nodes are left out unless
`--include-tests`, and so is a file-level `IMPORTS` edge whose
`import_scope` is `test` (`test_only_import_edges`; issue #659). `--by distance|instability|fan-in|fan-out|sdp-violations`
(instability ascending, the rest descending; isolated files last; ties on
fan-in, then path, then record ID). HEAD-anchored by default over a
`scan-history` store (head-view eligible, ADR 0015). Exit 0 answer, 1
`invalid_limit` / `unsupported_combination`, 2 `no_match`. Rows are leads,
never proof. Read-only, byte-identical across runs and across
`--graph`/`--data-dir`. See `docs/cli/stability.md`.

`eg query clone-divergence` joins `near-clones` with `scan-history`: the
twins are the near-clone pairs among live Rust functions/methods at each
repository's current commit (the `hotspots` anchor; the token after
the first `fn`, the twin's own name, is masked), and every co-live commit
(both twins present, at least one parent where both were present) sorts body
changes, judged against those co-live parents only, into co-edits and lone
edits. A fix merged in from a line without the other twin is a lone edit at
the merge, with `merged_in` {`parent_commit`, `introduced_by_commit`} (#648).
Lone edits
carry similarity before/after and `twin_split` (parent bodies identical apart
from the names). Only pairs with a lone edit are listed; identical pairs at
HEAD are counted in `exact_pairs_excluded`, all-co-edit pairs in
`lockstep_pair_count`, never-edited pairs in `untouched_pair_count`. Ranking:
twin splits, diverging lone edits, divergence (peak - head) and lone edits
descending, then record IDs. History lane: honors `--max-commits` /
`--commits-since` / `--history-budget` (ADR 0016) and reads symbol record
kinds only. Exit 0 answer (`no_lone_edits` when empty), 1 `invalid_limit` /
load / `--repo` errors, 2 `no_history` / `no_match`. Rows are leads, never
proof. Read-only and byte-identical across runs. See
`docs/cli/clone-divergence.md`.

`eg query hidden-coupling` joins `coupling`'s co-change signal with the code
edges at HEAD, repository-wide: per counted commit, every pair of files it
changed (`CHANGED_IN` plus `Change` records, so deletions count) gains one;
merges, boundary commits (no parent in the store: the root or a window start)
and commits changing more than `--max-commit-files` (default 30) files are
skipped and counted. Pairs at `--min-support` (default 3) with both files live
at HEAD are **linked** when a live HEAD-view edge labelled CALLS, CONSTRUCTS,
CONTAINS, DEFINES, IMPLEMENTS, IMPORTS, MENTIONS, REFERENCES or
REGISTERS_ROUTE (exhaustive `links_files`, #247; any call resolution) joins
them directly, else **hidden**; only hidden pairs are listed unless
`--include-linked`. Retired pairs are counted, never listed. Ranked by exact
Jaccard (`jaccard_v1`), then co-changes, then paths. History lane: the commit
side honors `--max-commits` / `--commits-since` / `--history-budget` and reads
change record kinds only; the structure side reads the head view. Exit 0
answer (`no_co_changing_pair` / `every_co_changing_pair_is_linked` when empty),
1 `invalid_limit` / load / `--repo` errors, 2 `no_history` / `no_match`. Rows
are leads, never proof. Read-only and byte-identical across runs and record
orders. See `docs/cli/hidden-coupling.md`.

`eg query rename-slips` points at the identifier a copy-paste forgot to
rename (CP-Miner style). Over the `near-clones` corpus (live Rust
functions/methods, one version per ID, HEAD-anchored by default), bodies with
EQUAL abstract Tree-sitter token sequences (identifiers `$id`, literals
`$lit`) form clone groups, so tokens align by index with no heuristic. Each
source entity (role: local / field / type / declared / macro / path segment;
locals split per binding, a `let` binding active after its statement) maps to
the suspect names at its positions; a strict-majority target of at least two
positions makes every other-NAME position a slip. Slips merge per
`(suspect, token)` with `corroborating_member_count`; reciprocal name swaps
carry `reciprocal_token_index` and rank after the rest at equal
corroboration. Only allow-listed ASCII identifiers are ever emitted, never
other body text. Exit 0 answer (`no_rename_slips` when empty), 1
`invalid_limit` / `unsupported_combination`, 2 `no_match`. Rows are leads,
never proof. Read-only, byte-identical across runs and across
`--graph`/`--data-dir`. See `docs/cli/rename-slips.md`.
