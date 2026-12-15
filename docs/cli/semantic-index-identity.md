# Semantic index identity — reading it, and what a refusal means

Issue #104. `eg query semantic` (and its `semantic-memory` / `semantic-context`
siblings) refuse to answer when the query embedder does not demonstrably share
the store's vector space.

## Why this exists

The semantic index stores dense vectors plus a dimension. **Two different models
can share a dimension** — several widely used sentence encoders are 384-dim — so
a dimension check alone cannot tell "same vector space" from "different vector
space that happens to be the same width".

Without an identity check, a model swap or a binary version bump yields a cosine
ranking computed **across incompatible vector spaces**, returned with a
confident-looking score attached. That is a guess masquerading as source truth,
and it fails *silently*, which is worse than refusing. `rg` cannot answer by
meaning, but it also never returns a confident ranking built on incompatible
math; the semantic lane only beats it if its answers are trustworthy by
construction.

So: an `--embed` write records **which model produced the index**, and a semantic
query proceeds only when the query embedder's identity matches it.

### What this gate does and does not detect

Be precise about the guarantee, because a compatibility gate that overstates
itself is its own kind of silent failure.

**Detected today:**

- A recorded identity differing from the query embedder on `provider`, `name`,
  `version`, or `content_hash` (exit `10`).
- Any dimension disagreement — against the physical vector index *and* against
  the vector the model actually returns (exit `9`).
- A legacy index with no recorded identity (exit `7`), and an index recording
  several distinct identities (exit `8`).

**NOT detected today:** a change in the model *weights* behind an unchanged
model name. `content_hash` is the literal string `unknown`, because the provider
boundary this crate uses does not expose model bytes to it. So a Hugging Face
cache that resolves the same model id to different weights produces a
**byte-identical identity tuple** and passes the gate. Closing that requires a
real weight hash from the provider boundary; until then, treat `content_hash` as
a reserved field, not a working defense.

Because the other three fields are compile-time constants of the producing
binary, the field that varies in practice is `version` — which is exactly the
"binary version skew" case, and is genuinely caught.

## What gets persisted

Every `--embed` write path — `eg ingest --embed`, `eg refresh --embed`, and the
`eg watch --embed` loop — writes one semantic-domain `EmbeddingModel` node
carrying the full [`EmbeddingModel`](../schema/semantic-drift.md) identity the
semantic-drift schema already defines:

| Field | Meaning |
|-------|---------|
| `provider` | Provider boundary that supplied the model. |
| `name` | Model name from the provider registry. |
| `version` | Producing binary's version pin. |
| `dim` | Dense vector dimensionality actually produced. |
| `content_hash` | BLAKE3 hash of model weights, or `unknown` when the provider does not expose them. `unknown` for the built-in default model — see "What this gate does and does not detect" above; the real weights hash for any other model (below). |

No new node kind, edge label, or trust class is introduced: `EmbeddingModel` is
an existing kind in the existing `semantic` domain.

### One model, one identity: write and query agree

Which identity a model records is decided in ONE place
(`reembed::resolve_embedding_model`), shared by every `--embed` write path
(`eg ingest`, `eg refresh`, `eg watch`, `eg init`, `eg scan --embed`),
`eg re-embed`, and `eg query semantic --embed-model`. The split is by MODEL,
never by command:

| Model | Recorded / declared identity | Availability |
|-------|------------------------------|--------------|
| The built-in default (`sentence-transformers/all-MiniLM-L6-v2`), by default or named explicitly | provider `aletheiadb_re_export`, `content_hash: unknown` | Loaded as before. |
| Any other model — a Hugging Face id or a local model directory, from `--embed-model` or an `[embeddings].model` pin | provider `huggingface` (hub id) or `local` (directory, recorded as `local/<slug>`), `content_hash` = BLAKE3 of the weights the vectors came from | Must be available locally; **never downloaded**. A missing model refuses with `embedding_model_unavailable_locally` (exit 12) before any store is created. |

So a store built with `--embed-model X` answers `eg query semantic
--embed-model X`, and an explicit `--embed-model <built-in name>` query answers a
store built with no override.

**Fixed bug.** Before this, every write path recorded the built-in scheme
(`aletheiadb_re_export`, `unknown`) under whatever model name it was given, while
`--embed-model` queries declared the full identity — so querying a store with
the exact non-default model that built it was refused with
`embedding_model_mismatch` (exit 10), and `--embed-model <directory>` could not
be ingested at all. A store written that way still records the old identity:
`eg re-embed --data-dir <DIR> --model <MODEL>` rewrites it in place to the full
identity (no re-scan), after which `--embed-model <MODEL>` queries answer. Until
then, `--embed` writes into it with the same model refuse with
`embedding_index_identity_conflict`, since the recorded and producing identities
differ.

The record ID is **fixed**: a store has exactly one physical vector index, so it
has exactly one identity, and a later `--embed` write supersedes the earlier one
at the same ID. Deriving the ID from the identity tuple instead would let two
identity records coexist — and since `eg forget` refuses every semantic-domain
record and `eg forget-repo` never evicts a repo-agnostic one, that state would be
**unrecoverable**: every semantic query would refuse forever with no in-place
remedy. A fixed ID keeps every bad state fixable by re-running `--embed`.

What actually prevents a mixed-model index is the **write-time refusal**:
embedding into a store whose index was built by a *different* model is refused
before anything is written, with the stable code
`embedding_index_identity_conflict` and a nonzero exit. So the natural in-place
"fix" after a version bump (`eg refresh --embed`) tells you plainly that you need
a fresh store, instead of quietly leaving the index holding vectors from two
models and reporting success. Re-embedding with the **same** model is allowed and
idempotent.

The identity node is repo-agnostic (it describes the store's index, not a
repository), carries no edges, and is not an orphan-checked kind, so an
`eg export` of the store stays `eg validate`-clean.

## Reading the indexed model identity

```powershell
eg inspect --data-dir .egregore
```

The JSON report carries a `semantic_index` block:

```json
{
  "semantic_index": {
    "index_present": true,
    "index_status": "loaded",
    "index_artifacts": null,
    "index_dimensions": 384,
    "identity_recorded": true,
    "indexed_models": [
      {
        "provider": "aletheiadb_re_export",
        "name": "sentence-transformers/all-MiniLM-L6-v2",
        "version": "0.1.0",
        "dim": 384,
        "content_hash": "unknown"
      }
    ]
  }
}
```

`--format text` prints the same facts as `semantic index: 384-dimensional
vectors` followed by one `embedding model: …` line per recorded identity. The
block is deterministic: identities are deduplicated and sorted, so repeated
`eg inspect` runs over an unchanged store are byte-identical.

`index_status` is the three-way state (issue #489):

| `index_status` | `index_present` | `index_dimensions` | Meaning |
|----------------|-----------------|--------------------|---------|
| `loaded` | `true` | the index's dimension | Queryable. |
| `unreadable` | `true` | `null` | Index files exist on disk; the engine skipped them at load. `index_artifacts` lists the files found. `null` dimensions is **not** evidence of absence — a skipped index never reports one. |
| `absent` | `false` | `null` | The store was never ingested with `--embed`. |

`--format text` says the same in words, and never calls an unreadable index
absent:

```text
semantic index: PRESENT BUT UNREADABLE — persisted index files exist on disk but the engine skipped them at load as corrupted or unreadable; this store WAS embedded, so this is not the never-embedded case
  index files: meta.idx, mappings.idx
  remedy: re-ingest the graph into a FRESH --data-dir …
```

`identity_recorded: false` with `index_present: true` means a **legacy** store —
embedded before identity stamping. Its compatibility is unverifiable, and
semantic queries against it are refused (see below).

## Refusal outcomes

Every refusal prints a stable machine-readable envelope on **stdout**, a one-line
human summary on **stderr**, and exits with a distinct nonzero code. A refused
query returns **no ranked result rows** — the gate runs before the query is even
embedded, so a refusal costs no model load.

| Exit | `code` | Condition |
|------|--------|-----------|
| `7` | `embedding_identity_unrecorded` | The vector index exists but records no model identity (legacy store). Compatibility is **unverifiable** — never assumed compatible. |
| `8` | `embedding_identity_ambiguous` | The index records **more than one** distinct producing model, so its vectors span several spaces and no single ranking is meaningful. |
| `9` | `embedding_dimension_mismatch` | The index holds vectors of a different dimensionality than the query embedder produces. |
| `10` | `embedding_model_mismatch` | **Same dimension, different model** — the silent-failure case this gate exists for. |
| `11` | `semantic_index_unreadable` | The vector index **exists on disk** but the engine skipped it at load as corrupted or unreadable (issue #489). Present-but-unreadable, never "absent". |

Unchanged outcomes:

| Exit | Condition |
|------|-----------|
| `0` | Identities match; results are returned **exactly as before** — same ranking, scores, ordering, and output schema. |
| `2` | The store has no vector index at all (never `--embed`ed), or the search matched nothing. A store that was simply never embedded is *not* an identity failure, and reporting one would be a false refusal. |

The two exit-`2` cases are told apart by a stable code prefixing the stderr line
(`eg query` lanes leave stdout empty on exit `2`, so the code rides stderr):
`semantic_index_absent:` for a store that was never `--embed`ed,
`no_semantic_matches:` for an index that exists but matched nothing, and
`scoped_no_match:` for a valid `--under` prefix that selected nothing (issue
#198). "Never embedded" and "embedded but nothing matched" are different operator
problems and must not look alike.

Envelope shape for the same-dimension mismatch:

```json
{
  "ok": false,
  "error": {
    "code": "embedding_model_mismatch",
    "message": "the semantic index was produced by … but the query embedder is …",
    "remedy": "re-ingest the graph into a fresh --data-dir with `eg ingest <graph> --adapter embedded --data-dir <NEW_DIR> --embed` …",
    "indexed_model": { "provider": "…", "name": "…", "version": "…", "dim": 384, "content_hash": "…" },
    "query_model":   { "provider": "…", "name": "…", "version": "…", "dim": 384, "content_hash": "…" },
    "differing_fields": ["name"]
  }
}
```

`differing_fields` names exactly which identity fields disagree, in a fixed
declared order (`provider`, `name`, `version`, `content_hash`), so the diagnostic
is byte-identical across runs and the operator never has to guess *why*.

## A corrupt index is not an absent one (issue #489)

`AletheiaDB` 0.2.0 loads per-property vector indexes in parallel **with error
isolation**: a corrupted or unreadable index is *skipped with a warning* instead
of aborting the load of every remaining index. For a server that is the right
call — one bad index should not take down the rest. For Egregore it converts a
**loud** failure into a **quiet** one, because a skipped index is simply missing
from the engine's index list. Before this was handled, the two states below were
indistinguishable:

| On disk | Engine reports | Pre-#489 answer |
|---------|----------------|-----------------|
| No index — never `--embed`ed | no `embedding` index | `semantic_index_absent`, exit `2` ✅ |
| Index present but corrupt | no `embedding` index (skipped) | `semantic_index_absent`, exit `2` ❌ |

"Your embeddings were never built" about a store whose embeddings **exist and
are damaged** is a data-loss condition reported as a benign configuration one —
the same class of failure `embedding_identity_unrecorded` exists to prevent. An
operator told the index is absent re-runs `eg ingest --embed` and never learns
that something corrupted the store.

So Egregore probes the store's own persisted index directory when the engine
reports no index. If `AletheiaDB`'s per-property index state
(`meta.idx`, `mappings.idx`, `current.usearch`, `current.usearch.mappings`) is
present on disk while the property is unregistered, that is *provably*
"present but skipped", and the query is refused with `semantic_index_unreadable`
at exit `11`:

```json
{"ok":false,"error":{
  "code":"semantic_index_unreadable",
  "message":"this store's semantic vector index EXISTS on disk (persisted index files: meta.idx, mappings.idx) but the engine did not load it — it was skipped as corrupted or unreadable, so the index is present-but-unreadable, NOT absent; it was built by …",
  "remedy":"re-ingest the graph into a FRESH --data-dir …",
  "index_artifacts":["meta.idx","mappings.idx"],
  "indexed_models":[{"provider":"…","name":"…","version":"…","dim":384,"content_hash":"…"}],
  "query_model":{"provider":"…","name":"…","version":"…","dim":384,"content_hash":"…"}
}}
```

`index_artifacts` is matched against a **fixed table** of `AletheiaDB` index
filenames, so no operator-controlled filename can ride into a diagnostic through
it, and the order is the declared one — the refusal is byte-identical across
runs. The recorded identity is disclosed too: knowing *which model* built the
index you just lost is what tells you whether re-ingesting reproduces it.

The `--embed` **write path refuses the same store**, before enabling anything.
This is not politeness — upstream documents the footgun explicitly: enabling a
vector index over skipped index files creates an **empty** index whose next
persistence cycle **overwrites the on-disk files, permanently losing the indexed
vectors**. Only `rebuild_vector_index` is a safe recovery, and Egregore never
calls `enable_vector_index` on a skipped index. Refusing leaves the damaged
store byte-identical and therefore still repairable.

**Limits of the detection**, stated plainly:

- The signal is **on-disk evidence**, not a recorded claim. A store whose index
  directory was deleted outright reports `absent` — correctly, in the sense that
  there is nothing left to read, but it cannot distinguish that from never
  having embedded.
- Upstream's skip warning goes to the process's stderr as plain text, not
  through an installable observability seam, so Egregore cannot quote the
  engine's own reason for the skip.
- No automatic repair. `eg` does not call `rebuild_vector_index` for you; the
  remedy is a fresh `--data-dir`.

The three-way state is also readable without running a query — see
`index_status` in the `semantic_index` block below.

**Output is allow-list only**: provider, name, version, dimension, content hash,
dimensions, field labels, the stable code, and the remedy. Never model bytes,
never vectors, never indexed source text, and never the operator's query string.

## Re-ingesting when the model changes

The remedy is always **re-ingest** (or the explicit `eg re-embed`, below),
never editing the store — the store is the record of what was actually
embedded, and mutating it would replace a detectable incompatibility with a
silent lie. Egregore never chooses, downloads, switches, or auto-upgrades an
embedding model, and never re-embeds a store on mismatch: the refusal stays
read-only, and moving the store is a separate operator command.

```powershell
# 1. See what the store was embedded with, and why the query was refused.
eg inspect --data-dir .egregore --format text

# 2a. Either re-embed in place (no re-scan; see docs/cli/re-embed.md):
eg re-embed --data-dir .egregore --model <MODEL_DIR_OR_CACHED_HF_ID>

# 2b. Or re-ingest into a FRESH data dir with the current binary's embedder.
eg scan . --out graph.jsonl
eg ingest graph.jsonl --adapter embedded --data-dir .egregore-new --embed

# 3. Confirm the new store records the identity you expect.
eg inspect --data-dir .egregore-new

# 4. Query it.
eg query semantic "request timeout handling" --data-dir .egregore-new
```

A **fresh** data dir matters for a model change via `ingest`, and Egregore
enforces it: re-embedding in place would leave the prior model's vectors in
the index alongside the new ones, so `eg ingest --embed` / `eg refresh
--embed` / the `eg watch --embed` loop **refuse before writing** when the
store's index was built by a different model, with the stable code
`embedding_index_identity_conflict`. `eg re-embed` is the exception that
proves the rule: it *replaces* every vector and supersedes the identity in
one transaction (rebuilding the index when the dimension changes), so no
mixed vector space ever exists — see `docs/cli/re-embed.md`.

```json
{"ok":false,"error":{
  "code":"embedding_index_identity_conflict",
  "message":"this store's semantic vector index was built by a different embedding model; …",
  "remedy":"re-ingest the graph into a fresh --data-dir …",
  "indexed_models":[{"provider":"…","name":"…","version":"…","dim":384,"content_hash":"…"}],
  "producing_model":{"provider":"…","name":"…","version":"…","dim":384,"content_hash":"…"}
}}
```

Nothing is written, so the store stays in the clean, actionable mismatch state
rather than becoming an un-rankable blend. A fresh dir is the only way to get one
clean vector space back — Egregore does not re-embed a store on mismatch.

### On the `version` field

`version` pins the **producing binary's** version. Per the issue's contract, *any*
identity field difference refuses — a version bump is explicitly one of the cases
this gate exists to catch, because a binary upgrade can change how the embedder is
built or which cached weights it resolves. The practical consequence: **upgrading
`eg` requires re-ingesting `--embed` stores** before semantic queries work again.
That is deliberate. Refusing costs a re-ingest; a silent cross-space ranking costs
an agent acting on a fabricated answer.

## Answering for the store's past (`--tx-as-of`)

`eg query semantic <query> --tx-as-of <RFC 3339 instant>` answers the semantic
lane **as the store knew it at that instant**. It exists because `AletheiaDB`
0.3.0 (upstream issue #3888, ADR-0063) made the temporal vector index rebuild
itself from the store's history: before 0.3.0 the index was in-memory only,
started empty at every open, and could never answer for an existing store's
past.
Since 0.4.0 (upstream ADR-0072) each snapshot is a change record rather than
an HNSW, so opening the throwaway copy no longer builds one HNSW per
vector-changing commit; an as-of search scans a small snapshot exactly or
builds an HNSW on first use.
The exact scan and the live HNSW compute cosine in `f32` in a different
order, so an as-of score can differ from the present answer's score for the
same vectors in its last bits (about 1e-7), so only rows whose scores are that
close could swap places. Repeated as-of runs stay byte-identical, and
the rows themselves are unchanged.

```powershell
eg query semantic "request timeout handling" --data-dir .egregore --tx-as-of 2026-11-30T18:00:00Z
eg query semantic "request timeout handling" --data-dir .egregore --tx-as-of 2026-11-30T18:00:00Z --embed-model <model that built the store then>
```

**Which clock.** The instant is compared against the store's own **commit
clock** — the moment each record version was physically written into this data
dir. That is NOT the record-body `transaction_time`/`ingested_at` fields that
`eg query symbol --tx-as-of` and other `--tx-as-of` lanes read, and it is NOT
valid time / Git commit time (use `scan-history` lanes for "the code at commit
X"). The engine clock resolves microseconds; finer precision in the instant is
truncated, and every commit inside the instant's microsecond is included.

**What is "as of".** Everything:

- **Ranking** comes from the temporal vector index's snapshot at the instant —
  the vectors each node carried then, including vectors a later `eg re-embed`
  has since overwritten in place.
- **Rows** (name, path, span, kind), **tombstones** (a record retracted *after*
  the instant still ranks; one retracted before it does not), **record
  versions** (a version written after the instant does not exist yet), and
  **repository attribution** (`--repo`, the `repository` field) are all read
  from the bi-temporal store at the instant.
- **The `#104` identity gate** compares the query embedder against the identity
  recorded **at the instant**. After `eg re-embed --model B`, the store's present
  answers only model B, but its past still answers only the model that built it
  — query the past with `--embed-model <that model>`. A model that never built
  the store at that instant is refused with the ordinary codes (`10` for same
  dim, different model).

**Output.** One additional leading JSONL line, then the unchanged contract
(`embedding_provenance`, `confidence`, `SemanticResult` rows):

```json
{"as_of":{"tx_as_of":"2026-11-30T18:00:00.000000Z","clock":"store_commit_clock","temporal_snapshots":3,"disclaimer":"..."}}
```

`temporal_snapshots` is how many vector-changing commits the rebuilt index
holds. Output is byte-identical across runs on an unchanged store: the
snapshots are rebuilt from commit timestamps in history order, never from the
wall clock.

**Additional outcomes** (added cases; no existing code changes meaning):

| Exit | `code` | Condition |
|------|--------|-----------|
| `1` | `invalid_timestamp` (stdout envelope) | `--tx-as-of` is not an RFC 3339 instant. Refused before any store I/O. |
| `2` | `semantic_index_absent_as_of:` (stderr) | The store held **no embedded nodes** at the instant (it was embedded later). An honest empty answer, worded distinctly from `semantic_index_absent:` ("never embedded"). |
| `15` | `temporal_index_coverage_exceeded` (stdout envelope) | The store DID hold embedded nodes at the instant, but the rebuilt temporal index holds no vectors there. Never reported as "nothing matched". |

The exit-`15` case is real, not theoretical: upstream snapshots only the newest
`DEFAULT_MAX_SNAPSHOTS` (10 000) vector-changing commits, replays only **hot**
history (versions moved to a cold tier are skipped with a warning), and skips
vectors whose dimension no longer fits the current index (a dimension-changing
`eg re-embed`). Choose a later instant.

The store as it is NOW must carry a loadable vector index, because the temporal
index is rebuilt on top of it: a never-embedded store keeps exit `2`
`semantic_index_absent`, and an unreadable index keeps exit `11`.

**Never writes your store.** Enabling the temporal index records a sidecar
(`indexes/temporal_vector_indexes.dat`) that `AletheiaDB` rebuilds at EVERY
later open — a cost every unrelated `eg` command would then pay. So the lane
copies the store to a temporary directory, enables the index there, answers,
and deletes the copy; your data dir is byte-identical afterwards. Nothing on
the write path enables the temporal index either.

**Honest limits.**

- Cost scales with the store: each query copies the data dir and rebuilds the
  temporal index (one HNSW snapshot per vector-changing commit; about one in
  ten is a full copy of the index) in memory. It is an investigation tool, not
  a hot path.
- `--tx-as-of` works locally and over `--daemon` / MCP `search_code`
  (#59/#53); `semantic-memory` / `semantic-context` do not offer it yet.
- Over the daemon the store is copied while the daemon holds its read lock
  (after persisting its indexes), so writes wait for the copy to finish; an
  encrypted store is refused with `not_implemented` (the copy is opened
  without key material).
- A past answer is a historical lead about what the store held, never a claim
  about the current code.

## Scope

- Applies to the local embedded lanes: `eg query semantic`,
  `eg query semantic-memory`, and `eg query semantic-context` — all three read the
  same shared vector index and carry the same hazard.
- Applies to the daemon `semantic_search` verb and the MCP `search_code` tool
  (#59/#53). The daemon loads no model, so the client declares the identity of
  the embedder that produced the vector in `params.query_identity`
  (`eg query semantic --daemon` and `search_code` always do); a client that
  sends none is gated as the built-in default model at the vector's width, and
  the answer says so (`query_identity_basis: "assumed_default"`). Refusals keep
  the daemon's wire codes (`missing_semantic_index`,
  `semantic_index_unreadable`, `incompatible_embedding_dimension`, and the new
  `embedding_identity_unrecorded` / `embedding_identity_ambiguous` /
  `embedding_model_mismatch`), and every refusal carries the local lane's exact
  refusal object in `error.details`, which the CLI prints with the local exit
  code and MCP forwards verbatim. HONEST LIMIT: a declared identity is the
  client's claim; the daemon checks it against the vector's width and the
  store's recorded identity, but cannot verify which weights produced the
  vector.
- No relevance/threshold calibration (#58), drift-signal quality (#55), or latency
  gating (#57).
- No cross-model vector translation. Mismatched spaces are not made comparable —
  they are refused.

## Related

- `docs/cli/query.md` — the `eg query semantic` surface.
- `docs/cli/inspect.md` — the `semantic_index` report block.
- `docs/schema/semantic-drift.md` — the `EmbeddingModel` identity vocabulary.
- `docs/cli/semantic-search-guidance.md` — how to use semantic results.
