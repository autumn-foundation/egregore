### Fixed

- `eg query blind-spots --data-dir` reads the reports of the store. It listed code that an agent
  had touched as code without evidence.
- `eg query belief-timeline` and `eg query conflicts` over a store find code that no report names.
  They answered `no_match` for live code, and now give the empty answer that says so.
