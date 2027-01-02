### Fixed

- A code feed needs much less memory on top of the open store: about 0.7 GB instead of 2.2 GB for a
  repository of 3,200 files. So `eg serve` no longer fails with `feed_memory_exceeded` after the
  first new commit of a large repository. A run packs the code that it holds, and plans writes only
  for the files that changed. Memory that it has freed no longer counts against
  `--feed-max-rss-mib`.
