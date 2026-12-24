# Egregore

Egregore is an `AletheiaDB`-backed knowledge graph substrate for agentic software engineering. It connects deterministic code facts, agent memory, project state, artifacts, and verification evidence in one temporal graph.

The current implemented slice is the code graph domain: it parses Rust, Python, TypeScript, and Go with Tree-sitter, emits stable JSONL graph records, replays Git history without mutating the working checkout, ingests records into an embedded AletheiaDB store, and exposes structural and semantic query helpers for agent workflows.

## Getting Started

This section walks you from a fresh clone to a fully queryable semantic search index of your codebase.

### 1. Prerequisites

- **Rust** (stable, edition 2024) — install via [rustup](https://rustup.rs)
- **Git** — for history replay
- **Python 3.8+** with **pip** — required once to download the embedding model

On MSVC (Windows), `.cargo/config.toml` sets `CXXFLAGS_x86_64_pc_windows_msvc=/MT` to align the C++ runtime used by the `embed_anything` / tokenizers native stack. This is already committed; no manual action needed.

### 2. Build

```powershell
cargo build --release
```

The release binary lands at `target/release/egregore.exe` (and `eg.exe` as a short alias). During development, substitute `cargo run --` for `egregore`.

### 3. Bootstrap your repository with `eg init` (recommended)

One command takes you from a fresh clone to a fully queryable structural +
semantic index:

```powershell
egregore init . --data-dir .egregore
```

`eg init` runs the whole capture pipeline in-process and prints a
machine-readable JSON bootstrap report:

1. **`scan_tree`** — parses the current working tree with Tree-sitter
   (`.rs`, `.py`, `.ts`/`.tsx`, `.go`) into a deterministic JSONL graph
2. **`scan_history`** — replays Git history **read-only**; your working
   tree, `HEAD`, and Git state are never mutated
3. **`ingest_history`** — ingests the history graph into the embedded store
4. **`ingest_tree`** — ingests the current tree last, **with semantic
   embeddings by default** (384-dimensional vectors for every file and
   symbol node), so uncommitted edits win over the commit they edit

```powershell
egregore init . --data-dir .egregore
# {
#   "command": "init",
#   "status": "rebuilt",
#   "stages": [ {"name": "scan_tree", "status": "completed", ...}, ... ],
#   "records": { "total": 1801, "per_domain": { "code": 1801 } },
#   "semantics": { "present": true, "model": { "name": "sentence-transformers/all-MiniLM-L6-v2", ... } },
#   "snapshot": { "head": "a1b2c3d4…", "dirty": false },
#   "store_state": "complete"
# }
```

Notes:

- **Embeddings are on by default.** The model (~90 MB) downloads automatically
  on first use. If generation is unavailable, `init` continues structurally
  and says so loudly in the report (`semantics.skipped_reason`,
  `store_state: "structural_only"`) — pass `--no-embed` to skip deliberately.
- **Idempotent.** A second `init` on an unchanged repository converges to a
  no-op: exit code 3, `status: "already_current"`, nothing rebuilt.
- **History is optional.** In a non-Git directory the history stages are
  skipped with recorded reasons and the tree store stays fully queryable.
- **Full history by default; bound it when you need to.** History replay
  re-extracts the whole tree at every commit, so its output (and ingest time)
  grows with commits × tree size. On a long-lived repository pass
  `--max-commits N`, `--since <RFC 3339>`, or `--from <rev>` (the
  `eg scan-history` window flags): e.g. `egregore init . --data-dir .egregore
  --max-commits 50`. The store records the window, so it is never mistaken for
  full history. Code deleted before the window is not in the store, so a bounded
  store cannot answer for it. Replay streams commit by commit to disk, so its
  memory stays flat however many commits you replay.

See [docs/cli/init.md](docs/cli/init.md) for the stage sequence, exit codes
(0/1/2/3), the full report schema, and the partial-store guarantees.

**Keep it current.** Leave this running while you work, and the store follows
every edit and commit (with full history, new commits are appended to the history too):

```powershell
egregore refresh . --data-dir .egregore --watch
```

A store built with a history window (`--max-commits` and the like) follows every
edit too, but its history is not extended: run the same `egregore init` again to
add the new commits.

See [docs/cli/refresh.md](docs/cli/refresh.md#auto-refresh---watch).

### 4. Query

**Structural queries** (exact name or file — work with or without embeddings):

```powershell
# Find a symbol by fully-qualified name (substitute one from your own code)
egregore query symbol <module::function> --data-dir .egregore --format text

# List all symbols defined in a file
egregore query file <path/to/file.rs> --data-dir .egregore --format text

# Pin a symbol query to a specific commit
egregore query symbol <module::function> --data-dir .egregore --at <commit-sha>

# Scope a query to one repository in a shared multi-repo store
egregore query symbol <function> --data-dir .egregore --repo owner/name
```

**Semantic queries** (natural language — needs the embedded store):

```powershell
# Default output is JSON; pass --format text for human-readable lines
egregore query semantic "write nodes to database storage" --data-dir .egregore
egregore query semantic "error handling and budget limits" --data-dir .egregore --limit 5
egregore query semantic "temporal history git commit tracking" --data-dir .egregore --format text
```

The example results below come from running these queries against Egregore's own
repository; your names, paths, and scores will differ.

Agent-citable JSON result (stable fields: `record_id`, `score`, `name`, `repo_relative_path`, `span`):

```json
{"record_id":"codegraph:v1:abc123","name":"EmbeddedAletheiaSink::write_record","repo_relative_path":"src/sink/embedded.rs","score":0.9231,"span":{"start_byte":4096,"end_byte":5200,"start_line":142,"end_line":168}}
```

Human-readable text output (`--format text`, not a stable parsing contract):

```
history::GitCommit score=0.4974 @ src/history.rs:138
history::list_commits score=0.4767 @ src/history.rs:168
history::git_output score=0.4610 @ src/history.rs:312
```

The semantic index finds code by **meaning**, not by name. Querying `"write nodes to database storage"` surfaces `EmbeddedAletheiaSink::write_record` even though none of those words appear in the function name.

The embedding step also records **which model produced the index** (provider, name, version, dimension, content hash). `eg query semantic` refuses to answer when the query embedder's identity does not match it — two different models can share a dimension, so a dimension check alone would let a model swap or a version bump return a cosine ranking computed across incompatible vector spaces as a confident answer. Read the recorded identity with `eg inspect --data-dir .egregore`; the refusal contract and the re-ingest workflow are in [`docs/cli/semantic-index-identity.md`](docs/cli/semantic-index-identity.md).

See [docs/cli/query.md](docs/cli/query.md) for the full JSON output contract, no-result exit codes, and operator actions.

### 5. Manual alternative (multi-step)

`eg init` is the recommended path. The multi-step sequence below builds the
identical store when you need finer control — inspecting an intermediate
graph, skipping history, or passing flags `init` does not expose:

```powershell
egregore scan . --out graph.jsonl
egregore scan-history . --out history.graph.jsonl
egregore ingest history.graph.jsonl --adapter embedded --data-dir .egregore
egregore ingest graph.jsonl --adapter embedded --data-dir .egregore --embed
```

On a long-lived repository, bound the history replay to recent commits with
`--max-commits N`, `--since <RFC 3339>`, or `--from <rev>`; the windowed graph
ingests the same way. See [docs/cli/scan-history.md](docs/cli/scan-history.md).

`scan`, `scan-history`, and `ingest` each build the graph's sidecar index
(`graph.jsonl.idx`, issue #447) automatically — targeted
`eg query … --graph` lanes then seek instead of cold-scanning the whole
JSONL. Pass `--no-index` to any of them to opt out, or rebuild explicitly
with `eg index graph.jsonl`. See [docs/cli/index.md](docs/cli/index.md).

To confirm what landed — totals plus per-domain, per-kind, and per-schema-version
counts grouped by trust class — inspect the store directly, with no daemon
(issue #125, the daemon-free analog of `eg inspect --daemon`):

```powershell
egregore inspect --data-dir .egregore
# {"records":4386,"nodes":1353,"edges":3033,...,"source":{"data_dir":".egregore","mode":"embedded"}}
egregore inspect --data-dir .egregore --format text
```

The read is strictly read-only and the JSON line is byte-identical across runs
on an unchanged store. See [docs/cli/inspect.md](docs/cli/inspect.md) for the
documented JSON contract.

The graph holds nodes (files, modules, symbols, imports, diagnostics) and edges (DEFINES, CALLS, IMPORTS, REFERENCES, CONTAINS). `MENTIONS` is a reserved edge label that no current language extractor emits; resolved usage is recorded as `REFERENCES`. See the [PRD schema](docs/prd/0001-codebase-knowledge-graph.md).

#### Scoping and Ignore Rules

When run in a Git repository root, `eg scan` automatically scopes the scan to **Git-tracked files only** (both committed and staged changes in the Git index). It honors `.gitignore` rules (including nested gitignores and negation `!`) by ignoring any untracked or ignored files.

If there are unsupported, untracked, or ignored files, the scan reports the count of skipped files for each supported language to `stderr`:
```
Skipped 3 .rs, 1 .py, 1 .ts/.tsx, 1 .go files by ignore rules
```

To list the skipped files in your repository, you can use Git:
- **Ignored files:** `git ls-files --others --ignored --exclude-standard`
- **Untracked files:** `git ls-files --others --exclude-standard`

If the target path is not a Git repository root, `eg scan` falls back to a filesystem walk that walks all files under the directory but hardcodes skipping `.git` and `target` directories.

For Rust, `CALLS` edges are resolved **across files inside the scanned repository** by a
deterministic repo-wide resolution pass (issue #152): a call site whose name matches exactly
one in-repo definition gets a `"resolution":"resolved"` edge, a name matching several in-repo
definitions gets an edge to every candidate labeled `"ambiguous"`, and a call with no in-repo
definition is recorded against a `Diagnostic` node labeled `"unresolved"` rather than dropped
or bound to an invented symbol. The resolution boundary is a documented contract: in-repo
cross-file resolution **yes**; cross-crate targets, trait dynamic dispatch, macro-expanded
call sites, and generic monomorphization **no** (see
[docs/prd/0001-codebase-knowledge-graph.md](docs/prd/0001-codebase-knowledge-graph.md)).

### 6. Setup preflight (`eg doctor`) and the embedding model

Before the semantic embedding step — or when `init` reports that embedding
generation was skipped — run the setup preflight to confirm this machine
has the tools and permissions needed:

```powershell
egregore doctor .
```

Exit 0 means the structural workflow (scan, ingest) is ready. `semantic_ready: true`
in the JSON output means Python and the embedding model cache are also in place.
Consult the `next_command` field in the output for the shortest path forward.

```powershell
# Human-readable version
egregore doctor . --format text
```

> **Note:** `eg doctor` is a _setup_ preflight — it runs before ingest and checks
> whether your local tools and permissions are correct. It is distinct from the
> post-ingest semantic index readiness report (issue #71), which checks whether an
> already-ingested store has adequate embedding coverage. See
> [docs/cli/doctor.md](docs/cli/doctor.md) for the full check matrix, exit codes,
> and the distinction between the two reports.

The semantic search feature uses `sentence-transformers/all-MiniLM-L6-v2` (384 dimensions, ~90 MB). `eg init` and `eg ingest --embed` download it automatically on first use. If the download fails, `eg init` continues structurally and says so in the report (`semantics.present: false`, `store_state: "structural_only"`); `eg ingest --embed` instead fails the ingest — re-run it once the model is cached, or bootstrap with `eg init`. Rust's TLS stack may not share your OS certificate store, so the most reliable way to prime the cache ahead of time is via Python:

```powershell
pip install -U sentence-transformers
python -c "from sentence_transformers import SentenceTransformer; SentenceTransformer('sentence-transformers/all-MiniLM-L6-v2')"
```

This downloads the model to `~/.cache/huggingface/hub/`, where Rust's `hf-hub` will find it on subsequent runs. You only need to do this once per machine.

### 7. Wire the MCP server into your agent

`eg mcp` is the agent integration path: a stdio MCP server exposing
citation-bearing evidence tools (`symbol_context`, `search_code`,
`blast_radius`, `store_freshness`, and more; `tools/list` names them all)
against a running daemon. Start the daemon, register the server in your
agent host with absolute `--data-dir` and `--repo-path` paths, and run the
handshake smoke test:

```powershell
egregore daemon start --data-dir .egregore
```

Copy-paste registration configs for Claude Code, Codex CLI, and Cursor, the
five-step operator flow, per-tool output contracts, and the
missing-store/stale-store error envelope an agent must gate on are in
[docs/cli/mcp.md](docs/cli/mcp.md).

---

## Why not just use ripgrep?

Structural and semantic queries return a typed, citable handle instead of every
line a text search would make an agent ingest — no false positives from comments
or string literals, and no bodies to read just to learn what a file defines.
That claim is test-enforced: reference matching runs over AST-derived text with
comment and string content removed, decoy calls in the accuracy corpus
(`corpus/accuracy/`) must yield zero `CALLS`/`REFERENCES` edges for the
`eg audit accuracy` gate to pass, and name-collision `CALLS` edges carry an
explicit `resolution` status (`resolved` / `ambiguous`) instead of being
asserted as uniquely resolved (issue #134).

That saving is **measured, not asserted**. On the pinned token-cost corpus
(`corpus/token_cost_corpus/`), counting answer tokens with one deterministic
method on both sides, the baseline-to-Egregore ratios are:

| Question | `eg` answer vs. `rg` baseline | Ratio |
|----------|-------------------------------|-------|
| Exact symbol lookup | `eg query symbol` vs. `rg -w <name>` | ~14× cheaper |
| File-defines lookup | `eg query file` vs. reading the file | ~3.6× cheaper |
| Semantic concept query | `eg query semantic --limit 10` vs. `rg -w 'k1\|k2\|…'` (concept keywords) | ~3.3× cheaper |
| **Aggregate** | | **~4.1× cheaper** |

Each side is measured fairly: the semantic baseline greps the *union of concept
keywords* a human would try (not one literal), and the Egregore answer is the
real `eg query semantic --limit 10` shape — so both reflect "explore this
concept", not a top-1 lookup against a broad search.

Reproduce it with `eg audit token-cost`; the gate fails if any class regresses
below 3×. The multiplier scales with the corpus — the more comment and
string-literal false positives a text search drags in, and the larger the file
bodies a structural answer summarizes, the larger the saving. See
[docs/cli/token-cost.md](docs/cli/token-cost.md).

**Cold query latency is budgeted, not just hoped for.** `eg audit
query-latency` measures cold wall-clock from process start to the first
emitted result line of `eg query symbol <NAME>` — 11 fresh processes each
against `--graph <JSONL>` and `--data-dir <embedded store>` on a pinned
reference corpus (`corpus/query_latency_corpus/`, ~10k records) — and fails
when p50 exceeds **2s**. The benchmark runs in CI, so a future change that
regresses cold lookup gets caught. See
[docs/cli/query-latency.md](docs/cli/query-latency.md).

---

## All commands

```powershell
egregore scan . --out graph.jsonl                          # current-tree extraction
egregore scan-history . --out history.graph.jsonl          # commit-by-commit temporal extraction
egregore inspect graph.jsonl                               # graph summary
egregore inspect --data-dir .egregore                      # embedded-store summary, no daemon
egregore ingest graph.jsonl --adapter dry-run              # validate without writing
egregore ingest graph.jsonl --adapter embedded \
    --data-dir .egregore                                   # structural store
egregore ingest graph.jsonl --adapter embedded \
    --data-dir .egregore-semantic --embed                  # structural + semantic store
egregore query symbol <name>  --data-dir .egregore
egregore query file   <path>  --data-dir .egregore
egregore query semantic <text> --data-dir .egregore-semantic
egregore query lanes                                  # capability manifest: every query lane, JSON
egregore query diagram <symbol> --graph graph.jsonl   # citable local call neighborhood (mermaid/dot/json/text; see docs/cli/diagram.md)
egregore import-codex session.jsonl --out agent.graph.jsonl  # Codex session/rollout import
egregore bundle export --root-selector <selector> \
    --graph <path> --out <path>                            # export evidence bundle
egregore bundle inspect <path>                              # inspect bundle manifest
egregore bundle verify <path>                               # verify bundle integrity, coverage, and safety
egregore daemon start --data-dir .egregore                   # local shared-store daemon
egregore mcp --data-dir .egregore                            # stdio MCP server: read-only agent tools (see docs/cli/mcp.md)
egregore import github <owner>/<repo> --out github.jsonl   # GitHub issues/PRs → project graph (docs/cli/github-import.md, docs/schema/import-github.md)
```

---

## Status

Implemented surfaces:

- `scan` — current-tree JSONL extraction (Rust, Python, TypeScript, Go via Tree-sitter)
- `scan-history` — commit-by-commit temporal extraction
- `verify-scan` — re-scan twice with pinned time/identity and verify byte-for-byte stability (issue #239); see [docs/cli/verify-scan.md](docs/cli/verify-scan.md)
- `inspect` — graph summary over a JSONL file, an embedded store (`--data-dir`, no daemon), or a running daemon
- `risk` — how closely to review a change: its size ranked against past changes, your own rules, reasons with `path:line`, and tests to run; see [docs/cli/risk.md](docs/cli/risk.md)
- `ingest` — dry-run, embedded AletheiaDB, and daemon adapters
- `import-codex` — Codex session/rollout JSONL → agent-memory graph records (M3)
- `query symbol / file / semantic` — structural and semantic agent queries
- `mcp` — stdio MCP server exposing agent tools (`symbol_context`, `search_code`, `blast_radius`, … ; `tools/list` names them all) against a running daemon; see [docs/cli/mcp.md](docs/cli/mcp.md)
- Incremental file-cache planning with tombstones
- AletheiaDB embedding re-export through the optional `embeddings` feature
- Query helpers for symbol-at-commit workflows, and a semantic drift record schema with ranking lanes (`query drift`, `query drift-reach`). No `eg` command writes drift records yet; an external producer must supply them
- HNSW vector index via `embeddings` feature (enabled by default)
- `bundle` — export, verify, and inspect redaction-safe evidence bundles (Issue #68)

`embedded-aletheiadb` is enabled by default and uses the published `aletheiadb` crate with `semantic-search`, `semantic-temporal`, and `semantic-diagnostics`.

On MSVC, this repo sets `CXXFLAGS_x86_64_pc_windows_msvc=/MT` in `.cargo/config.toml` so AletheiaDB's optional `embeddings` feature can link the transitive `embed_anything`/tokenizers native C++ stack consistently.

## Usage

```powershell
cargo run -- scan . --out graph.jsonl
cargo run -- scan-history . --out history.graph.jsonl
cargo run -- inspect graph.jsonl
cargo run -- ingest graph.jsonl --adapter dry-run
cargo run -- ingest history.graph.jsonl --adapter embedded --data-dir .egregore

# Import a rust-swe-agent / Maxwell's Daemon .traj file as agent-memory records
cargo run -- import-traj run.traj --out agent-memory.jsonl
cargo run -- ingest agent-memory.jsonl --adapter embedded --data-dir .egregore

# Query from a JSONL graph (where-is-this-symbol, what-does-this-file-define)
eg query symbol scan_repository --graph graph.jsonl
eg query file src/lib.rs --graph graph.jsonl
eg query symbol scan_repository --graph history.graph.jsonl --at <commit-sha>
eg query symbol scan_repository --graph history.graph.jsonl --as-of 2026-05-01T00:00:00Z

# Query directly from an ingested AletheiaDB store
eg query symbol scan_repository --data-dir .egregore
eg query file src/lib.rs --data-dir .egregore

# Flag agent notes whose cited code has drifted since recording (freshness lead, not a truth claim)
eg query evidence-freshness --graph history.graph.jsonl --stale-only

# Export and verify evidence bundles (Issue #68)
eg bundle export --root-selector symbol:scan_repository --graph graph.jsonl --out bundle.json
eg bundle inspect bundle.json
eg bundle verify bundle.json --format text
```

The primary binary is `egregore`; `eg` is also built as a short CLI alias.

Query output is newline-delimited JSON by default (`--format json`). Pass `--format text` for human-readable terminal output. See [docs/cli/query.md](docs/cli/query.md) for the stable output schema.

## Primary Documents

- Product vision: [docs/prd/0000-egregore-vision.md](docs/prd/0000-egregore-vision.md)
- Code graph requirements: [docs/prd/0001-codebase-knowledge-graph.md](docs/prd/0001-codebase-knowledge-graph.md)
- **Agent-memory domain schema (v1):** [docs/schema/agent-memory.md](docs/schema/agent-memory.md)
- **Agent-actions and PatchArtifact schema (v1):** [docs/schema/agent-actions.md](docs/schema/agent-actions.md)
- **Verification-evidence domain schema (v1):** [docs/schema/verification.md](docs/schema/verification.md)
- **Project-graph domain schema (v1):** [docs/schema/project-graph.md](docs/schema/project-graph.md)
- **User-context domain schema (v1):** [docs/schema/user-context.md](docs/schema/user-context.md)
- **Local project/task JSONL file format (v1):** [docs/schema/local-project-jsonl.md](docs/schema/local-project-jsonl.md)
- **Semantic drift domain schema (v1):** [docs/schema/semantic-drift.md](docs/schema/semantic-drift.md)
- **Record schema-version policy:** [docs/schema/schema-versioning.md](docs/schema/schema-versioning.md)
- **Producer identity envelope (v1):** [docs/schema/producer-version.md](docs/schema/producer-version.md)
- **Redaction schema (v1):** [docs/schema/redaction.md](docs/schema/redaction.md)
- **Bi-temporal selector grammar (v2):** [docs/schema/temporal-selectors.md](docs/schema/temporal-selectors.md)
- **Symbol identity ADR:** [docs/adr/0004-symbol-identity.md](docs/adr/0004-symbol-identity.md)
- Architecture decisions: [docs/adr/README.md](docs/adr/README.md)
- **Daemon runtime discovery contract (v1):** [docs/schema/daemon-runtime.md](docs/schema/daemon-runtime.md)
- **Daemon HTTP wire contract (v1):** [docs/schema/daemon-api.md](docs/schema/daemon-api.md)
- **Daemon query verb set (v1):** [docs/schema/daemon-query.md](docs/schema/daemon-query.md)
- **Repository node identity (v2):** [docs/schema/repository-identity.md](docs/schema/repository-identity.md)
- **Evidence bundle CLI reference:** [docs/cli/bundle.md](docs/cli/bundle.md)
- **Project configuration (`egregore.toml`) CLI reference:** [docs/cli/config.md](docs/cli/config.md)
- Implementation plans: [docs/plans/](docs/plans/)

## Development

```powershell
cargo xtask fmt --fix        # cargo fmt --all
cargo xtask lint             # fmt check + clippy -D warnings + the xtask's own tests
cargo xtask test             # cargo test --all-targets for all four feature configs
cargo xtask test --config nova   # one config: default | no-default-features | nova | all-features
```

Every CI job is a `cargo xtask` task (ADR 0010), so these are exactly the commands CI runs. `cargo xtask --help` lists them all, including `query-latency`, `query-budget`, `ci` (every PR job in sequence), `dist` and `publish`.
