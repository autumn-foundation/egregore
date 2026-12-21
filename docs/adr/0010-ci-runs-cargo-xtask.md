# ADR 0010: Every CI Job Is a `cargo xtask` Task Written with smop

## Status

Accepted, 2026-12-11. (Numbered 0010 so it does not collide with the
per-commit history-delta ADR 0009 in flight on the fork.)

## Context

CI was shell inline in two workflows. `ci.yml` held the fmt, clippy and
test commands, the test-matrix feature flags and the `--test-threads=2`
reasoning, and the two latency gates as `cargo build` plus a binary path.
`release.yml` built `eg`, copied it, ran `sha256sum` and drove `gh release`
in bash. A contributor had to read the YAML to run what CI runs, the
commands in `CLAUDE.md` and `README.md` had drifted from it (no
`--test-threads=2`, no latency gates), and the release steps ran only on
Linux.

## Decision

- An `xtask` workspace member (`publish = false`) holds every CI and release
  step. `.cargo/config.toml` aliases `xtask = "run --quiet --package xtask --"`.
  The root package stays the only `default-members` entry, so a bare
  `cargo build` / `cargo test` at the root is unchanged.
- The xtask uses [smop](https://docs.rs/smop) 0.4 with only the features it
  needs (`sh`, `fs`, `path`, `cli`, `script`, `script-signals`, `hash`):
  `sh::cargo()` / `sh::cmd()` echo and run each command, `script::main`
  maps a failed command to its own exit code, `script::guard` stops at
  Ctrl-C, and `hash::sha256_file` writes the `sha256sum`-format checksum
  zerg reads.
- Tasks: `fmt`, `clippy`, `lint` (CI's fmt + clippy job, plus the xtask's
  own tests), `test --config <name>` (one matrix cell; no `--config` runs
  all four), `query-latency`, `query-budget`, `ci` (every PR job in
  sequence), `dist` and `publish edge|version`.
- Each workflow step is a single `cargo --locked xtask <task>` line. The
  outer `--locked` stops the alias's own `cargo run --package xtask` build
  from silently rewriting a stale `Cargo.lock` before any task runs, and
  every dependency-resolving cargo call the tasks make passes `--locked` too
  (`plan::LOCKED`). Two xtask unit tests hold both rules. Environment
  setup stays in YAML: checkout, caches, `apt-get install ripgrep`, and the
  GCC 13 toolchain for the release build.
- The argument lists live in plain functions (`xtask/src/plan.rs`,
  `xtask/src/release.rs`) with unit tests; the runners are thin wrappers.

## Consequences

- `cargo xtask lint` / `cargo xtask test` are exactly what CI runs, on any OS.
- Clippy now runs with `--workspace`, so the xtask itself is held to the
  same pedantic/nursery lints as Egregore.
- smop raised two lockfile patch versions it requires as minimums
  (`anyhow` 1.0.102 to 1.0.105, `sha2` 0.11.0 to 0.11.3) and added
  `signal-hook` 0.4 beside the 0.3 already in the tree.
- A new CI step is a task in `xtask/src`, not shell in a workflow.
