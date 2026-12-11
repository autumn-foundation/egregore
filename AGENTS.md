# Egregore Agent Guide

## Project Shape

Egregore is a standalone Rust project for building an AletheiaDB-backed knowledge graph substrate for agentic software engineering. Keep the repo independent from AletheiaDB release mechanics; integrate through thin adapter boundaries and documented schema contracts.

The current implemented domain is code graph extraction: current and historical codebase structure becomes deterministic graph records that can share an AletheiaDB store with future agent memory, project/task, artifact, and verification-evidence domains.

## Current Status

The MVP extraction, CLI, embedded ingest, history replay, incremental cache, semantic drift, and query helper surfaces are implemented with tests.

Primary commands:

```powershell
cargo run -- scan . --out graph.jsonl
cargo run -- scan-history . --out history.graph.jsonl
cargo run -- inspect graph.jsonl
cargo run -- ingest graph.jsonl --adapter dry-run
cargo run -- ingest history.graph.jsonl --adapter embedded --data-dir .egregore
```

The primary binary is `egregore`; `eg` is also built as a short CLI alias.

Egregore links `AletheiaDB` 0.2.0. Storage-substrate change only — record IDs, schema versions, the JSONL contract, and query output are unaffected. Two operator-visible effects: the string-interner cap rose 100k → 10M (the adapter sets it explicitly at open, from the same constant that bounds the ingest preflight), and a data dir left by a hard-killed pre-0.2.0 build is refused on open until drained. See `docs/cli/store-upgrade.md`; 0.2.0's opt-in subsystems (namespaces, schema constraints, property indexes) are not enabled.

## Working Rules

- Use SPEC-PROOF-RED-GREEN-REFACTOR for implementation work.
- No behavior ships without a test.
- Keep core graph extraction deterministic and filesystem-local.
- Keep deterministic code facts separate from agent-authored observations through typed nodes, provenance, and evidence links.
- History replay must read Git objects without mutating the user's active checkout.
- Prefer Tree-sitter for syntax parsing rather than ad hoc regex parsing.
- Keep AletheiaDB writes behind an adapter so embedded, daemon, SDK, or CLI transports can swap without changing the extractor.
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
