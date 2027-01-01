### Changed

- `eg scan` takes half the memory or less on code where many types share
  method names, and up to 17% fewer instructions. It builds each call edge
  when it writes it. A scan of glam 0.32.1, which ran out of memory with
  15 GB, now peaks at 3.7 GB. The graph is the same.
