### Added

- `eg query context` and `eg query subsystem` say in `unjoined_claims` how many claims cite only code that
  is not there, such as a symbol that was renamed.

### Fixed

- `eg query context`, `subsystem`, `failures` and the other lanes show the claims that agents
  record over MCP or `eg serve`. Until now they were left out without a word. This includes the
  claims that a store has already.
