### Added

- The `freshness` of each MCP answer has `repositories`: the commit of each repository that the
  answer is about, and the time of its last scan. A served index has no working tree to compare
  with, so its verdict is always `unknown`.
