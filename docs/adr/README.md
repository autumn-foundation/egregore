# Architecture Decision Records

Store ADRs here for decisions that change the project shape, graph schema, persistence boundary, or parser strategy.

Use filenames like `0001-standalone-repo.md`.

- [0004: Stable Symbol Identity](0004-symbol-identity.md)
- [0006: Tamper-Evidence via the AletheiaDB Provenance Hash Chain](0006-tamper-evidence-provenance-chain.md)
- [0007: Ambiguous Symbol Recall Is Disambiguated, Never Merged](0007-ambiguous-symbol-disambiguation.md)
- [0008: A Served Index for a Fleet of Agents](0008-a-served-index.md)
- [0009: Per-Commit History Deltas](0009-per-commit-history-deltas.md)
- [Spans in the Index](spans-in-the-index.md)
- [0010: Every CI Job Is a `cargo xtask` Task Written with smop](0010-ci-runs-cargo-xtask.md)
- [0011: An Ephemeral Sidecar Store Beside the Graph](0011-an-ephemeral-sidecar-store.md)
- [0012: Auto-Refresh Is a Polling `eg refresh --watch`](0012-auto-refresh.md)
- [0013: Unit-Cached History Replay](0013-unit-cached-history-replay.md)
- [0014: Codegraph Record IDs Carry an Identity Epoch, Not the Schema Version](0014-codegraph-id-prefix-epoch.md)
- [0015: Current-State Lanes Read the Head View of History](0015-head-view-history-reads.md)
- [0016: History Reads Are Windowed, Targeted and Budgeted](0016-history-windows-and-budgets.md)
- [0017: Non-Codegraph ID Prefixes Stay Coupled to Their Schema Version, for Now](0017-domain-id-prefixes-stay-coupled.md)
- [0018: A Store's String IDs Stay Append-Only Across Restarts](0018-string-ids-stay-append-only.md)
- [0019: Repeated Imports and Modules Get a Source-Order Ordinal](0019-repeated-import-and-module-identity.md)
- [0020: The Daemon Keeps the Head View and Rebuilds Only What a Verb Names](0020-daemon-reads-keep-the-head-view.md)
- [0021: A Change's Risk Score Is Its Size, Ranked Against Past Changes](0021-size-ranked-change-risk.md)
- [0022: The Servers Give Memory Back](0022-memory-at-rest.md)
- [0023: A Committed Write Receipt Lasts 24 Hours](0023-write-receipts-expire.md)
- [0024: The Daemon Answers the Tools From the Store](0024-tools-answered-in-the-daemon.md)
- [0025: Code History as AletheiaDB Versions](0025-history-as-versions.md)
- [0026: Reads Take From the Versions Only What They Show](0026-reads-from-history-versions.md)
- [Vectors Beside the Store](vectors-beside-the-store.md)
- [The Database Is the Engine](the-database-is-the-engine.md)
- [One Build for Every Mutant](one-build-for-every-mutant.md)
- [Problems Only the Merge Has](problems-only-the-merge-has.md)
- [Low-Risk Pull Requests Merge Themselves](low-risk-prs-merge-themselves.md)
