### Fixed

- A claim that an agent records over MCP (`record_observation`, `record_decision`, `record_failure`)
  says so again: its producer has `transport: "mcp"`, and a claim of `eg write` has no `transport`.
  The store does not know this of an MCP claim that was recorded while the mark was missing.
