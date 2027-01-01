### Fixed

- `eg query evidence-path`, `eg query blind-spots` and `eg export` find the link from a claim to the
  code that it cites again. Over a store, `evidence-path` said `no_path`, and `blind-spots` listed
  the code as code without evidence. `eg audit memory-evidence-health` no longer reports each such
  link as `array_without_edge`. This includes the claims that a store has already.
