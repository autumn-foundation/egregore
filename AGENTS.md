# Egregore Agent Guide

## Project Shape

Egregore is a standalone Rust project for building an AletheiaDB-backed knowledge graph substrate for agentic software engineering. Keep the repo independent from AletheiaDB release mechanics; integrate through thin adapter boundaries and documented schema contracts.

The current implemented domain is code graph extraction: current and historical codebase structure becomes deterministic graph records that can share an AletheiaDB store with future agent memory, project/task, artifact, and verification-evidence domains.

## Current Status

Extraction, history replay, the store, the server and every query command are implemented with tests.

Primary commands:

```powershell
cargo run -- scan . --out graph.jsonl
cargo run -- scan-history . --out history.graph.jsonl
cargo run -- inspect graph.jsonl
cargo run -- ingest graph.jsonl --adapter dry-run
cargo run -- init . --data-dir .egregore
cargo run -- refresh . --data-dir .egregore
```

The primary binary is `egregore`; `eg` is also built as a short CLI alias.

The surface map in CLAUDE.md names every command and its page in `docs/cli/`.

Egregore links `AletheiaDB` 0.7.0. A store never goes back to an older version: the first open is one way. See `docs/cli/store-upgrade.md`; CLAUDE.md carries the current dependency pins.

## Check your own patch

Before you open a pull request, run `cargo run --release -- risk .` for uncommitted work or `cargo run --release -- risk . --range trunk..HEAD` for a branch. It ranks the size of the change against past changes, names the rules in `egregore.toml` that it matched, and lists tests to run. See `docs/cli/risk.md`.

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
| Why might a test be flaky? | `eg query test-hazards --test <name as CI prints it> --graph G --format text` | ~8 s |
| Declared dependency versions | `eg query manifest-deps --name <crate> --graph G --format text` | ~6 s |

Limits: prefer this tree graph. A `scan-history` graph works for the lanes above (they read its head view, ADR 0015) but takes about 50 s and 6.6 GB for this repository's full history; history lanes, `--at` and `--all-history` rebuild only the commits and record kinds they need (ADR 0016), and a read past `--history-budget` (default 1M records, about 9 GB) is refused with `history_read_over_budget`: narrow a history lane with `--max-commits N` or `--commits-since <RFC 3339>` (for example `recency --max-commits 20`, 42 s here). `who-imports` sees `use` declarations only, so a module that callers reach by full path (`crate::history_delta::…`) answers `no_match`; use `transitive-callers` on its functions instead. Calls whose receiver type is unproven are `ambiguous` and link every same-named method. `--max-depth 1` keeps caller lists readable.

## Working Rules

- Use SPEC-PROOF-RED-GREEN-REFACTOR for implementation work.
- No behavior ships without a test.
- A change that a user can see adds a file in `changelog.d/` (its `README.md` has the format). Do not edit `CHANGELOG.md`: only a release does.
- Keep core graph extraction deterministic and filesystem-local.
- Keep deterministic code facts separate from agent-authored observations through typed nodes, provenance, and evidence links.
- History replay must read Git objects without mutating the user's active checkout.
- Prefer Tree-sitter for syntax parsing rather than ad hoc regex parsing.
- Keep the database behind `src/engine/store`. Nothing else opens it.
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
```

Every CI job is a `cargo xtask` task (ADR 0010), so these are exactly the commands CI runs. `cargo xtask --help` lists them all, including `query-latency`, `query-budget`, `ci` (every PR job in sequence), `dist` and `publish`.

For ingestion work, also test against a temporary AletheiaDB data dir before touching the shared memory store.
