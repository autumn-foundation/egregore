# Egregore Agent Guide

## Project Shape

Egregore is a standalone Rust project for building an AletheiaDB-backed knowledge graph substrate for agentic software engineering. Keep the repo independent from AletheiaDB release mechanics; integrate through thin adapter boundaries and documented schema contracts.

The current implemented domain is code graph extraction: current and historical codebase structure becomes deterministic graph records that can share an AletheiaDB store with future agent memory, project/task, artifact, and verification-evidence domains.

The primary binary is `egregore`; `eg` is also built as a short CLI alias. Issue numbers (`#NNN`) in code and docs refer to the upstream `autumn-foundation/egregore` tracker.

## Where the detail lives

This file is deliberately short. Detailed behavior lives in docs; read the relevant doc before changing a surface, and update it in the same PR.

- `docs/cli/<command>.md` — the per-command reference (one file per `eg` subcommand or query lane, e.g. `docs/cli/deps.md`, `docs/cli/who-imports.md`). `docs/cli/query.md` is the query-lane overview and `docs/cli/query-lanes.md` the lane catalog.
- `docs/feature-contracts.md` — the full behavioral contract for every shipped surface (exit codes, determinism, trust labels, honest limits, issue history), grouped by area. This is where the long-form notes that used to live in this file went.
- `docs/schema/` — persisted record contracts; `docs/schema/schema-versioning.md` owns `SCHEMA_VERSION` / `CACHE_SCHEMA_VERSION` bump rules.
- `docs/schema/store.md` — the store (`src/engine/store`, ADR `the-database-is-the-engine`). Its write rule is proved in `formal/verus`; change the rule and the proof in one commit.
- `docs/schema/extractor.md` — how `src/engine/extract` reads code into the store, where each fact goes, and the comparison with `eg scan`. A change of what `eg scan` extracts needs the same change there: `cargo xtask store` compares the two.
- `docs/schema/reports.md` — tasks, reviews, checks, claims, posts, errors and spans in the store, and the feeds that write them.
- `docs/schema/tools.md` — the tools of `eg serve` and `eg mcp` (`src/engine/tools`) and how they answer. A query of a tool is a constant in `questions.rs`; a test fails when its plan reads a whole label.
- `docs/schema/lanes.md` — how each `eg query` lane reads the store, and what differs from a graph file. A lane says what it reads in `src/cli/engine_read.rs`. A difference in a record that `tests/engine/records/same.rs` allows is on that page.
- `docs/adr/` — architecture decisions (e.g. ADR-0004 symbol identity). `docs/prd/`, `docs/rfcs/`, `docs/design/`, `docs/plans/` hold product and design history.
- `docs/cli/store-upgrade.md` — AletheiaDB upgrade notes and store compatibility.
- `docs/ci/test-health.md` — CI verdict path timings, the flake census, the quarantine ledger and the `cargo xtask rerun` protocol.
- `README.md` — user-facing getting started.

## Primary commands

```powershell
cargo run -- scan . --out graph.jsonl
cargo run -- scan-history . --out history.graph.jsonl
cargo run -- scan-logs app.log --repo-path . --out log.graph.jsonl
cargo run -- inspect graph.jsonl
cargo run -- index graph.jsonl
cargo run -- validate graph.jsonl
cargo run -- init . --data-dir .egregore
cargo run -- ingest graph.jsonl --adapter dry-run
cargo run -- ingest log.graph.jsonl --adapter embedded --data-dir .egregore
cargo run -- inspect --data-dir .egregore
cargo run -- refresh . --data-dir .egregore --watch
cargo run -- risk . --range trunk..HEAD
cargo run -- query context <symbol> --graph graph.jsonl
cargo run -- query deps <symbol> --graph graph.jsonl
cargo run -- query semantic "request timeout handling" --data-dir .egregore --under src/engine
cargo run -- query semantic-memory "parser edge case on empty input" --data-dir .egregore
```

Example invocations with exit codes for every query lane are in `docs/feature-contracts.md` ("Command examples and corpus scope") and each lane's `docs/cli/` page.

## Surface map

Every command is here; a test (`src/cli/doc_surface_map.rs`) fails when one is missing. A command's page is `docs/cli/` plus the name as written below, with spaces as hyphens (`export scip`: `export-scip.md`). An area with a group in brackets leaves the group out of its names, so `deps` there is `eg query deps`, and its page `deps.md`. A page with another name follows in brackets, for the whole list joined by `/`; (`--help`) means that no page exists yet.

| Area | Commands | More pages |
| --- | --- | --- |
| Extraction | `scan`, `scan-history`, `refresh`, `init`, `verify-scan`, `scan-logs`, `resolve-frames`, `link-logs`, `config show` (`config.md`), `doctor` | `crate-attribution.md`, `test-production-roles.md`, `history-safety.md` |
| Store | `ingest`, `inspect`, `repos`, `freshness`, `export`, `export scip`, `index`, `validate`, `forget`, `forget-repo`, `keygen` (`encrypted-store.md`), `bundle export` / `bundle verify` / `bundle inspect` (`bundle.md`), `schema export` / `schema list` (`schema.md`) | `embedded-concurrency.md`, `store-upgrade.md` |
| Structural queries (eg query …) | `symbol` / `symbols` / `context` / `file` / `at` / `locate` / `subsystem` / `implementors` / `uses` / `resolve` / `cost` (`query.md`), `orient`, `deps`, `tests`, `diagram`, `transitive-callers`, `transitive-callees`, `path`, `who-imports`, `who-constructs`, `who-matches`, `swapped-args`, `change-impact`, `blast-radius`, `cycles`, `evidence-path`, `load-bearing`, `stability`, `lanes` (`query-lanes.md`) | `corpus-modes.md` |
| History queries (eg query …) | `deltas`, `public-api-deltas`, `lifeline`, `since`, `origin`, `who` / `changes` / `drift` (`query.md`), `coupling`, `hidden-coupling`, `churn`, `recency`, `ownership`, `hotspots`, `clone-divergence` | |
| Inventory queries (eg query …) | `public-api`, `undocumented`, `unreferenced`, `dead-code`, `deprecated-symbols`, `complexity`, `diagnostics`, `blind-spots`, `risk-markers`, `suppressions`, `unsafe-sites`, `unsafe-reach`, `panic-reach`, `effects`, `async-blocking`, `lock-order`, `dropped-errors`, `test-hazards`, `hash-order`, `call-habits`, `unwrap-expect`, `debt-markers`, `manifest-deps`, `advisories`, `advisory-paths`, `producer-drift`, `clones`, `near-clones`, `rename-slips`, `stale-mentions` | |
| Semantic (eg query …) | `semantic` / `similar` (`query.md`), `semantic-memory` (`semantic-memory-recall.md`), `semantic-context` (`semantic-search-guidance.md`), `drift-reach` | |
| Runtime logs and spans | `query log-deltas` (`log-deltas.md`), `query error-context` (`error-context.md`), `query error-owners` (`error-owners.md`), `query hot-paths` (`hot-paths.md`), `import span-rollups` (`docs/schema/span-rollup.md`) | `docs/schema/log-graph.md` |
| Agent memory: record | `import-claude-code` / `import-codex` / `import-traj` / `import-antigravity` (`agent-sessions.md`), `watch` (`--help`), `link-evidence`, `write observation` (`supersede-write.md`), `write decision`, `write failure`, `write artifact` (`five-domain-join.md`), `write command-evidence` / `write verification` (`criteria-coverage.md`), `decide` (`policy-context.md`), `retire` / `reinstate` (`retire.md`) | `redaction.md`, `docs/schema/agent-memory.md` |
| Agent memory: ask (eg query …) | `sessions` (`agent-sessions.md`), `session` (`session-retrospective.md`), `memory` (`memory-audit.md`), `failures` (`failure-history.md`), `failure-hotspots`, `conflicts`, `belief-timeline`, `evidence-freshness`, `track-record` (`agent-track-record.md`), `trust-audit`, `redaction-audit`, `retirement` (`retire.md`), `policy` (`policy-context.md`), `candidates` / `audit` (`--help`) | `recall-supersession.md` |
| Project: ask (eg query …) | `task` (`task-queries.md`), `task-list`, `task-ready`, `task-overlap`, `task-evidence-gate` | |
| Project: import | `import github` (`github-import.md`), `import-local-tasks` (`local-tasks.md`), `import docs` (`docs-import.md`), `import littleguy-runs` (`docs/schema/littleguy-run.md`), `import board` (`docs/schema/board-post.md`) | |
| Served index | `serve` (`/mcp`, `/feed/code`, `/feed/github`, `/feed/runs`, `/feed/board`, `/feed/project`, `/feed/logs`, `/feed/status`), `mcp` | `docs/adr/0008-a-served-index.md` |
| Verification: capture | `capture-tests`, `capture-bench`, `capture-coverage`, `capture-proof` | |
| Verification: ask (eg query …) | `verification-coverage`, `verification-freshness`, `bench` (`query-bench.md`) | |
| Change review | `risk`, `brief`, `mutants`, `collide` | |
| Audits (eg audit …) | `citations` (`citation-audit.md`), `token-cost`, `control-catalog`, `evidence-pack assemble` / `evidence-pack verify` (`evidence-pack.md`), `review-coverage`, `criteria-coverage`, `evidence-links` (`evidence-link-audit.md`), `memory-health`, `memory-evidence-health` | |
| Quality gates of eg itself | `audit accuracy` (`accuracy.md`), `audit query-latency` (`query-latency.md`), `audit query-budget` (`query-budget.md`), `audit symbol-latency` (`symbol-latency.md`), `audit semantic-relevance` (`semantic-relevance-eval.md`), `eval-semantic` (`semantic-search-guidance.md`), `eval-memory-recall` (`semantic-memory-recall.md`), `eval-drift` (`drift-calibration.md`) | |
| Protected artifacts | `protected capture` / `protected get` / `protected list` (`protected-artifacts.md`) | |

## Cross-cutting invariants

These hold across every surface; the per-command docs say how each lane honors them.

- **Deterministic output.** Every query and export is byte-identical across runs on an unchanged input, independent of record order, with stable sort keys. No wall clock unless a flag pins it.
- **Citations.** Rows carry stable record IDs plus repo-relative path/span handles (or a documented absent-span reason). Answers are leads, never proof; each lane carries a disclaimer saying so.
- **Typed absence.** Empty, no-match, ambiguous, and capability-unavailable outcomes have distinct stable codes and exit codes; never a silent empty answer, never a guess. Adding a new outcome adds a code, never renumbers an existing one.
- **Trust separation.** Code facts, agent claims, project state, runtime observations, and verification evidence stay in separate typed sections. An agent-authored claim is never evidence for itself; a runtime observation is never verification. See the derived `trust` field (#114) in `docs/feature-contracts.md`.
- **Redaction and allow-lists.** Output is allow-list only; raw transcript, log, command, or source text never enters the graph or a diagnostic. Values read back from a store are operator-controlled: control-sanitize and length-cap free text, never truncate handles (#104 doctrine).
- **Exhaustive classifiers.** Classifications over `NodeKind` / `EdgeLabel` are `match`es with no wildcard arm, so a new variant fails to compile until classified (#247 completeness invariant).
- **Corpus scope.** Over a `scan-history` store, current-state lanes default to HEAD-anchored and disclose `corpus_mode`; `--all-history` / `--at-head` opt in or out. See `docs/cli/corpus-modes.md`.
- **Deleted code stays searchable.** A symbol the current code no longer has is never hidden or answered as live: `query symbol` returns it as a `status: deleted` row with a `deletion` basis (commit / refresh / absent_at_head), and HEAD-anchored lanes treat it as absent. See "Deleted symbols stay searchable" in `docs/feature-contracts.md` and `docs/cli/query.md`.
- **Read-only reads.** `--data-dir` reads open a private copy (`src/adapters/read_copy.rs`), never the live directory: an open rewrites index files. One process at a time has a store open to write (`store_contended` on conflict); see `docs/cli/embedded-concurrency.md`.
- **Schema bumps.** Changing extracted facts bumps the domain `SCHEMA_VERSION` and `CACHE_SCHEMA_VERSION`, by which the store knows the files that an older `eg` read; follow `docs/schema/schema-versioning.md`. A codegraph ID's `codegraph:vN:` prefix is the identity epoch `CODEGRAPH_ID_EPOCH`, not `SCHEMA_VERSION` (ADR 0014): a shape-only bump leaves every ID unchanged, and only an identity-preimage change bumps the epoch.

## Dependency pins to respect

- Egregore links **`AletheiaDB` 0.7.0**. A store never goes back to an older version: the first open is one way. See `docs/cli/store-upgrade.md`.
- Every `EmbedderBuilder` load must pass `.revision(model_cache::cached_hub_revision(id))` so cached and staged local models load with zero network traffic. Any new model-load site must do the same.
- Set no `max_interned_strings`: a store that reaches a string cap stops saving its indexes.

## Check your own patch

Before you open a pull request, run `cargo run --release -- risk .` for uncommitted work or `cargo run --release -- risk . --range trunk..HEAD` for a branch. It ranks the size of the change against past changes, names the rules in `egregore.toml` that it matched, and lists tests to run. See `docs/cli/risk.md`.

To see what the tests of your change do not check, use `eg mutants`: it writes a patch with small breaks of the lines you added, and one build tries them all. `docs/cli/mutants.md` has the loop.

To see whether trunk or another open branch moved under yours, use `eg collide origin/trunk <your-branch>`: it lists what fits on each branch and not in their merge, also when Git sees no conflict. See `docs/cli/collide.md`.

## Orient with eg first

Use Egregore on itself before grepping (dogfooding, follow-up to #532). One command builds the release `eg`, scans this repository (about 30 s; `egregore.toml` keeps `tests/fixtures/` and `corpus/` out) and prints a two-level map with the most-referenced symbols:

```powershell
cargo xtask orient                 # or: cargo xtask orient --eg <path-to-eg>
```

Then answer questions against `target/egregore/self.graph.jsonl` (`G` below). Rows cite record IDs and `path:line`; they are leads, not proof.

| Question | Command | Cost here |
| --- | --- | --- |
| Where is X defined? | `eg query symbol <qualified::name> --graph G --format text` | <1 s |
| Find by partial name | `eg query symbols "*fragment*" --graph G --format text` | ~15 s |
| What does a file define? | `eg query file src/fs.rs --graph G --format text` | <1 s |
| What is at `file:line`? | `eg query at src/fs.rs:120 --graph G` | <1 s |
| Who imports a module? | `eg query who-imports crate::adapters --graph G --format text` | <1 s |
| Who calls X? | `eg query transitive-callers <name> --max-depth 1 --graph G --format text` | ~12 s |
| Which tests cover X? | `eg query tests <name> --graph G --format text` | ~13 s |
| Biggest / most depended-on files | `eg query load-bearing --limit 10 --graph G --format text` | ~12 s |
| What touches processes, network, files, env, clock? | `eg query effects --kind process --graph G --format text` (`--from <name>` for one function's reach) | ~10 s |
| Which async code blocks its thread? | `eg query async-blocking --graph G --format text` (`--entry <name>` for a function that async code is about to call) | ~8 s |
| Which locks are taken under this one, and can the order deadlock? | `eg query lock-order --lock <Type.field> --graph G --format text` | ~8 s |
| What breaks, and what stays silent, when an enum gets a variant? | `eg query who-matches <Enum> --graph G --format text` (`--names <Variant>` for the places a similar variant has) | ~6 s |
| Did two same-typed arguments change places, or did I miss a call after reordering parameters? | `eg query swapped-args --graph G --format text` (`--callee <name>` for every call of one function) | ~8 s |
| Which failed writes does nobody hear of? | `eg query dropped-errors --effect fs_write --graph G --format text` (`--from <name>` for what one command can swallow) | ~8 s |
| Why might a test be flaky? | `eg query test-hazards --test <name as CI prints it> --graph G --format text` | ~8 s |
| Can hash-map order leak into an output? | `eg query hash-order --graph G --format text` (`--from <name>` for one function's reach) | ~8 s |
| Did my function skip a call its peers make? | `eg query call-habits --under src/fs.rs --graph G --format text` | ~8 s |
| Declared dependency versions | `eg query manifest-deps --name <crate> --graph G --format text` | ~6 s |

Limits: prefer this tree graph. A `scan-history` graph works for the lanes above (they read its head view, ADR 0015) but takes about 50 s and 6.6 GB for this repository's full history; history lanes, `--at` and `--all-history` rebuild only the commits and record kinds they need (ADR 0016), and a read past `--history-budget` (default 1M records, about 9 GB) is refused with `history_read_over_budget`: narrow a history lane with `--max-commits N` or `--commits-since <RFC 3339>` (for example `recency --max-commits 20`, 42 s here). `who-imports` sees `use` declarations only, so a module that callers reach by full path (`crate::history_delta::…`) answers `no_match`; use `transitive-callers` on its functions instead. Calls whose receiver type is unproven are `ambiguous` and link every same-named method. `--max-depth 1` keeps caller lists readable.

## Working Rules

- Use SPEC-PROOF-RED-GREEN-REFACTOR for implementation work.
- No behavior ships without a test.
- A change that a user can see adds a file in `changelog.d/` (its `README.md` has the format). Do not edit `CHANGELOG.md`: only a release does.
- Keep core graph extraction deterministic and filesystem-local.
- Keep deterministic code facts separate from agent-authored observations through typed nodes, provenance, and evidence links.
- History replay must read Git objects without mutating the user's active checkout.
- Spawn every `git` process through `crate::git_command::git()`, never `Command::new("git")`: it pins repository-configured programs (`core.fsmonitor`, signature checks) off and never fetches, and a unit test enforces it. Only the served code feed may use `network_git()`.
- Prefer Tree-sitter for syntax parsing rather than ad hoc regex parsing.
- Keep the database behind `src/engine/store`. Nothing else opens it or writes to it.
- Use the published `aletheiadb` crate. Do not use a local path dependency.
- Do not depend on `embed_anything` directly. Use AletheiaDB's `embeddings` feature and re-export boundary.
- Keep `.cargo/config.toml`'s MSVC C++ CRT flag unless the upstream tokenizers/esaxx-rs link mismatch is fixed.
- Do not introduce network crawling or remote repository fetching in the MVP. The exceptions are the `eg serve` code and GitHub feeds (ADR 0008): they fetch only the remote or API base that a caller with the serve token names, and never crawl.

## Expected Verification

Run these before claiming implementation work is done:

```powershell
cargo xtask fmt --fix        # cargo fmt --all
cargo xtask lint             # fmt check + clippy -D warnings + the xtask's own tests
cargo xtask test             # cargo test --all-targets for all four feature configs
cargo xtask test --config nova   # one config: default | no-default-features | nova | all-features
cargo xtask store            # memory budget and eg-scan comparison of the new store
cargo xtask verus            # Verus proofs in formal/verus (downloads Verus, or set VERUS)
cargo xtask rerun --config nova    # same-commit rerun protocol + shuffle canary (20 runs); docs/ci/test-health.md
```

Every CI job is a `cargo xtask` task (ADR 0010), so these are exactly the commands CI runs. CI invokes them as `cargo --locked xtask <task>` and every task's cargo call passes `--locked`, so a manifest change pushed without its `Cargo.lock` fails instead of re-resolving; run `cargo --locked xtask lint` to check that locally. `cargo xtask --help` lists them all, including `query-latency`, `query-budget`, `ci` (every PR job in sequence), `dist` and `publish`.

CI (`.github/workflows/ci.yml`) runs these same tasks on every pull request and every push to trunk: `cargo xtask lint`, `cargo xtask test --config <name>` for each of the four configs, `cargo xtask store`, `cargo xtask verus`, `cargo xtask query-latency` and `cargo xtask query-budget`, on `ubuntu-latest`. `release.yml` runs `cargo xtask dist` and `cargo xtask publish`. A new CI step is a task in `xtask/src`, not inline shell in a workflow. Running the matrix locally remains the pre-push practice — CI is the backstop, not a substitute.

For ingestion work, also test against a temporary AletheiaDB data dir before touching the shared memory store.

### Toolchain pin

The toolchain is pinned at the repo root by `rust-toolchain.toml` to an **exact**
version with the `rustfmt` and `clippy` components:

```toml
[toolchain]
channel = "1.95.0"
components = ["rustfmt", "clippy"]
```

Why an exact pin rather than bare `stable`: bare `stable` still drifts as the
channel advances, and a stray `rustup` override to a newer channel that lacks
`rustfmt`/`clippy` has made clean trunk fail the `clippy` gate in some
containers. Pinning the exact gate version with the two required components
makes `cargo fmt`/`cargo test`/`cargo clippy` deterministic across every
environment — rustup auto-installs the pinned toolchain (with components) on the
first `cargo` invocation.

To bump it: edit `channel` in `rust-toolchain.toml` deliberately, then re-run
the full verification matrix above under the new version and confirm the whole
matrix passes before committing the bump.
