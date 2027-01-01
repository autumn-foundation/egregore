### Added

- `eg mutants` lists small breaks of the Rust lines that a change adds, and the tests that reach
  them. `--patch` writes one change that holds every break behind its own switch, so one build
  shows which of them no test notices. See [docs/cli/mutants.md](docs/cli/mutants.md).
