### Security

- `eg forget` and `eg forget-repo --confirm` take the content of the records
  out of the current state of the store. Before, only the command line hid
  them, and the MCP tools of `eg mcp` and `eg serve` still gave out forgotten
  claims and the source and commits of an evicted repository. A store on which
  an older `eg` forgot something keeps that content until you run the same
  command again. A `query` with `AS OF` or `BETWEEN` still reads the versions
  from before ([forget.md](/docs/cli/forget.md)).
