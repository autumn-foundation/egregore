# Changelog

The notable changes of each release. The format is that of
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). Before 1.0, a new minor version can
break something, and its section says what.

The section of a version is also the text of its GitHub release.

## [Unreleased]

### Changed

- `blast_radius` of a file with many possible callers takes 20 to 45% fewer instructions. The
  answer is the same.
Each change since the last release is a file in [changelog.d](changelog.d/README.md).
### Fixed

- `eg query context`, `subsystem`, `failures` and the other lanes show the claims that agents
  record over MCP or `eg serve`. Until now they were left out without a word. This includes the
  claims that a store has already.

### Added

- `eg query context` and `eg query subsystem` say in `unjoined_claims` how many claims cite only code that
  is not there, such as a symbol that was renamed.
- The `freshness` of each MCP answer has `repositories`: the commit of each repository that the
  answer is about, and the time of its last scan. A served index has no working tree to compare
  with, so its verdict is always `unknown`.

## [0.1.0] - 2026-12-31

The first release with a version. Until now the only build was `edge`, which changes with each
push to trunk.

`eg` keeps a repository, its whole history and what is known about it in one local database, and
answers questions about them. Each answer names its records and `path:line`.

### What it does

- **Reads code.** Rust, Python, TypeScript and Go: files, symbols, calls, imports, types and
  Cargo dependencies. A call that could mean more than one function names each of them and says
  that it is not sure.
- **Knows the past.** `eg init` reads the Git history and `eg refresh` follows it. A question can
  name a commit or a time, and code that was deleted is still found.
- **Answers questions** with more than 100 query commands: callers and callees, blast radius,
  tests of a function, churn, coupling, ownership, public API changes, and more.
  `eg query lanes` lists them.
- **Searches by meaning** with a code model of 18 MB that runs on your machine.
- **Reviews a change.** `eg risk` ranks the size of a change against past ones, applies your own
  rules, and names the lines to read and the tests to run.
- **Remembers.** It takes agent sessions, decisions, failures, tasks, test results and error logs,
  links them to the code, and keeps what an agent claims apart from what was measured.
- **Serves agents.** `eg mcp` is a local MCP server. `eg serve` gives the same tools, and feeds,
  over HTTP to a fleet.
- **Encrypts a store** on request (`eg keygen`, `eg init --encrypted`).

### Good to know

- **A store of an earlier `edge` build is refused.** Its layout is gone, and so are `eg daemon`,
  `eg repair` and `eg re-embed`. Make a new store with `eg init`.
  [store-upgrade.md](docs/cli/store-upgrade.md) says how the reports come over.
- **Keep one version per store.** The store is on AletheiaDB 0.7.0, and an `eg` with an older
  AletheiaDB cannot open it again.
- The binary is for Linux x86_64 with glibc 2.34 or newer, such as Ubuntu 22.04. On other systems, build from source.
- The JSON of the query commands can still change before 1.0.

[Unreleased]: https://github.com/autumn-foundation/egregore/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/autumn-foundation/egregore/releases/tag/v0.1.0
