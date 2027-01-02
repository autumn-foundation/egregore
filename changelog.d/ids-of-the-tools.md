### Fixed

- Every command with `--data-dir` takes the IDs that the MCP tools give, such as `Observation:<key>`. Until
  now `eg forget` and `eg retire` said that the record does not exist, and `eg query` found nothing.
- A claim of `eg write` that cites such an ID shows in `eg query context` and the other lanes. This
  includes the claims that a store has already.
