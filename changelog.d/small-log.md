### Changed

- A new store keeps a smaller write-ahead log: files of 4 MB and not 64 MB, and one full file and
  not two. Each `eg query --data-dir` copies the store, and now copies 47% less for the history
  of ripgrep and 37% less for that of this repository. A store that is there keeps its log;
  [store-upgrade.md](docs/cli/store-upgrade.md#a-smaller-log) says how to get a small one.
