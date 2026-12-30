# eg query

Query an existing graph JSONL for symbols, files, who last changed a symbol, semantic drift records, or by natural-language similarity.

## Synopsis

```text
eg query symbol   <NAME>  --graph <PATH>    [--at <COMMIT> | --as-of <INSTANT>] [--candidate <HANDLE>] [--repo <SELECTOR>] [--package <NAME>] [--role all|production|test] [--repo-path <DIR>] [--format json|text]
eg query symbol   <NAME>  --data-dir <DIR>  [--at <COMMIT> | --as-of <INSTANT>] [--candidate <HANDLE>] [--repo <SELECTOR>] [--package <NAME>] [--role all|production|test] [--repo-path <DIR>] [--format json|text]
eg query symbols  <PATTERN> --graph <PATH>  [--case-insensitive] [--at-head | --all-history] [--repo <SELECTOR>] [--package <NAME>] [--format json|text]
eg query symbols  <PATTERN> --data-dir <DIR> [--case-insensitive] [--at-head | --all-history] [--repo <SELECTOR>] [--package <NAME>] [--format json|text]
eg query file     <PATH>  --graph <PATH>    [--at <COMMIT> | --as-of <RFC3339> | --at-head | --all-history] [--repo <SELECTOR>] [--role all|production|test] [--repo-path <DIR>] [--format json|text]
eg query file     <PATH>  --data-dir <DIR>  [--at <COMMIT> | --as-of <RFC3339> | --at-head | --all-history] [--repo <SELECTOR>] [--role all|production|test] [--repo-path <DIR>] [--format json|text]
eg query who      <NAME>  --graph <PATH>    [--at <COMMIT> | --as-of <RFC3339>] [--repo <SELECTOR>] [--repo-path <DIR>] [--format json|text]
eg query who      <NAME>  --data-dir <DIR>  [--at <COMMIT> | --as-of <RFC3339>] [--repo <SELECTOR>] [--repo-path <DIR>] [--format json|text]
eg query drift            --graph <PATH>    [--limit N] [--repo <SELECTOR>] [--format json|text]
eg query drift            --data-dir <DIR>  [--limit N] [--repo <SELECTOR>] [--format json|text]
eg query drift-reach      --graph <PATH>    [--repo <SELECTOR>] [--max-depth N] [--limit N] [--callers-per-row N] [--at-head | --all-history] [--format json|text]
eg query load-bearing     --graph <PATH>    [--repo <SELECTOR>] [--by load|lines|bytes|symbols|fan-in] [--limit N] [--dependents-per-row N] [--at-head | --all-history] [--format json|text]
eg query stability        --graph <PATH>    [--repo <SELECTOR>] [--by distance|instability|fan-in|fan-out|sdp-violations] [--limit N] [--violations-limit N] [--zone-distance PERMILLE] [--include-tests] [--at-head | --all-history] [--format json|text]
eg query near-clones      --graph <PATH>    [--repo <SELECTOR>] [--under <PREFIX>] [--min-similarity PERCENT] [--min-tokens N] [--rename-insensitive] [--families] [--limit N] [--at-head | --all-history] [--format json|text]
eg query rename-slips     --graph <PATH>    [--repo <SELECTOR>] [--under <PREFIX>] [--min-tokens N] [--min-corroboration N] [--limit N] [--at-head | --all-history] [--format json|text]
eg query semantic <QUERY> --data-dir <DIR>  [--limit N] [--repo <SELECTOR>] [--under <PREFIX>] [--embed-model <MODEL>] [--tx-as-of <RFC3339>] [--format json|text]
eg query semantic-context <QUERY> --data-dir <DIR> [--limit N] [--min-score F] [--repo <SELECTOR>]
eg query semantic-memory <QUERY> --data-dir <DIR> [--limit N] [--repo <SELECTOR>] [--verified-only] [--format json|text]
eg query semantic-memory <QUERY> --data-dir <DIR> [--collapse] [--collapse-mode auto|embedding-cosine|normalized-text] [--similarity-threshold F] [--limit N] [--repo <SELECTOR>] [--verified-only] [--format json|text]
eg query similar <HANDLE> --data-dir <DIR>  [--limit N] [--format json|text]
eg query implementors <TRAIT> --graph <PATH>   [--at <COMMIT>] [--as-of <INSTANT>] [--repo <SELECTOR>] [--format json|text]
eg query implementors <TRAIT> --data-dir <DIR> [--at <COMMIT>] [--as-of <INSTANT>] [--repo <SELECTOR>] [--format json|text]
eg query context  <NAME>  --graph <PATH>    [--repo-path <DIR>] [--max-records N] [--candidate <RECORD_ID|FILE:SPAN>] [--max-tokens N | --max-bytes N]
eg query task     <HANDLE> --graph <PATH> [--at-head | --all-history]
eg query task-ready       --graph <PATH>    [--format json|text]
eg query task-ready       --data-dir <DIR>  [--format json|text]
eg query task-overlap     --graph <PATH>    [--format json|text] [--status <LIST>]
eg query task-overlap     --data-dir <DIR>  [--format json|text] [--status <LIST>]
eg query task-evidence-gate <HANDLE> --graph <PATH>    [--format json|text]
eg query task-evidence-gate <HANDLE> --data-dir <DIR>  [--format json|text]
eg query task-list            --graph <PATH>    [--format json|text] [--status <FILTER>]
eg query task-list            --data-dir <DIR>  [--format json|text] [--status <FILTER>]
eg query memory   <HANDLE> --graph <PATH>   [--verified-only] [--max-records N]
eg query failures <HANDLE> --graph <PATH>   [--repo <SELECTOR>] [--max-records N]
eg query change-impact <HANDLE> --graph <PATH> [--repo <SELECTOR>] [--depth N] [--max-records N]
eg query transitive-callers <HANDLE> --graph <PATH> [--repo <SELECTOR>] [--max-depth N] [--at <COMMIT> | --as-of <RFC3339>] [--format json|text]
eg query transitive-callees <HANDLE> --graph <PATH> [--repo <SELECTOR>] [--max-depth N] [--at <COMMIT> | --as-of <RFC3339>] [--format json|text]
eg query tests <HANDLE> --graph <PATH> [--repo <SELECTOR>] [--max-depth N] [--at <COMMIT> | --as-of <RFC3339>] [--daemon --data-dir <DIR>] [--format json|text]
eg query diagram <HANDLE> --graph <PATH> [--repo <SELECTOR>] [--depth N] [--max-nodes N] [--at <COMMIT> | --as-of <RFC3339>] [--format mermaid|dot|json|text]
eg query deps     <HANDLE> --graph <PATH>   [--repo <SELECTOR>] [--at <COMMIT> | --as-of <RFC3339>] [--format json|text]
eg query deltas   <BASE> <HEAD> --graph <PATH> [--repo <SELECTOR>]
eg query coupling <PATH>  --graph <PATH>    [--repo <SELECTOR>] [--base <COMMIT> --head <COMMIT> | --at <COMMIT> | --as-of <RFC3339>] [--min-support N] [--limit N] [--format json|text]
eg query lifeline <SYMBOL> --graph <PATH>   [--repo <SELECTOR>] [--format json|text]
eg query origin   <SYMBOL> --graph <PATH>   [--repo <SELECTOR>] [--at <COMMIT> | --as-of <RFC3339>] [--format json|text]
eg query public-api       --graph <PATH>   [--repo <SELECTOR>]
eg query undocumented     --graph <PATH>   [--repo <SELECTOR>] [--limit N] [--include-private] [--format json|text]
eg query ownership [PATH] --graph <PATH>   [--at <COMMIT> | --as-of <RFC3339>] [--repo <SELECTOR>] [--threshold <PERCENT>] [--limit N] [--format json|text]
eg query error-owners <HANDLE> --graph <PATH> [--repo <SELECTOR>] [--threshold <PERCENT>] [--limit N] [--format json|text]
eg query hot-paths        --graph <PATH>   [--repo <SELECTOR>] [--under <PREFIX>] [--hours N | --range BASE..HEAD] [--sort p95|error-rate|count] [--limit N] [--format json|text]
eg query unreferenced     --graph <PATH>   [--repo <SELECTOR>]
eg query dead-code        --graph <PATH>   [--repo <SELECTOR>] [--limit N] [--format json|text]
eg query deprecated-symbols --graph <PATH> [--repo <SELECTOR>] [--file <PATH>] [--format json|text]
eg query redaction-audit --graph <PATH> [--repo <SELECTOR>] [--format json|text]
eg query blind-spots      --graph <PATH>   [--repo <SELECTOR>] [--kind symbol|file] [--format json|text]
eg query track-record     --graph <PATH>   [--repo <SELECTOR>] [--format json|text]
eg query trust-audit      --graph <PATH>   [--format json|text]
eg query session <ID>     --graph <PATH>   [--format json|text]
eg query cycles   [SCOPE] --graph <PATH>   [--repo <SELECTOR>] [--format json|text]

eg query at       <PATH>:<LINE> --graph <PATH> [--at <COMMIT>] [--repo <SELECTOR>]
eg query locate   <PATH>:<LINE> --graph <PATH> [--at <COMMIT> | --as-of <INSTANT>] [--repo <SELECTOR>] [--format json|text]
eg query locate   <PATH>:<LINE> --data-dir <DIR> [--daemon] [--at <COMMIT> | --as-of <INSTANT>] [--repo <SELECTOR>] [--format json|text]
eg query cost             --graph <PATH> [--task <HANDLE>] [--session <ID>] [--verification verified|failed] [--limit N] [--format json|text]
eg query resolve  <RECORD_ID> --graph <PATH>    [--at <COMMIT> | --as-of <RFC3339>] [--format json|text]
eg query resolve  <RECORD_ID> --data-dir <DIR>  [--at <COMMIT> | --as-of <RFC3339>] [--format json|text]
eg query resolve  <RECORD_ID> --data-dir <DIR>  --daemon [--at <COMMIT> | --as-of <RFC3339>] [--format json|text]
eg query manifest-deps    --graph <PATH>   [--name <CRATE>] [--repo <SELECTOR>] [--format json|text]
eg query advisories       --graph <PATH>   --advisory-db <DIR> [--name <CRATE>] [--repo <SELECTOR>] [--format json|text]
eg query advisory-paths   --graph <PATH>   --lockfile <FILE> --advisory-db <DIR> [--name <CRATE>] [--repo <SELECTOR>] [--format json|text]
eg query churn            --graph <PATH>    [--repo <SELECTOR>] [--limit N] [--format json|text]
eg query churn            --data-dir <DIR>  [--repo <SELECTOR>] [--limit N] [--format json|text]
eg query clones           --graph <PATH>    [--repo <SELECTOR>] [--min-size N] [--limit N] [--format json|text]
eg query clones           --data-dir <DIR>  [--repo <SELECTOR>] [--min-size N] [--limit N] [--format json|text]
eg query complexity       --graph <PATH>    [--repo <SELECTOR>] [--limit N] [--format json|text]
eg query complexity       --data-dir <DIR>  [--repo <SELECTOR>] [--limit N] [--format json|text]
eg query hotspots         --graph <PATH>    [--repo <SELECTOR>] [--limit N] [--format json|text]
eg query hotspots         --data-dir <DIR>  [--repo <SELECTOR>] [--limit N] [--format json|text]
eg query clone-divergence --graph <PATH>   [--repo <SELECTOR>] [--under <PREFIX>] [--min-similarity PERCENT] [--min-tokens N] [--rename-insensitive] [--limit N] [--format json|text]
eg query clone-divergence --data-dir <DIR> [--repo <SELECTOR>] [--under <PREFIX>] [--min-similarity PERCENT] [--min-tokens N] [--rename-insensitive] [--limit N] [--format json|text]
eg query hidden-coupling  --graph <PATH>    [--repo <SELECTOR>] [--under <PREFIX>] [--min-support N] [--max-commit-files N] [--include-linked] [--limit N] [--format json|text]
eg query hidden-coupling  --data-dir <DIR>  [--repo <SELECTOR>] [--under <PREFIX>] [--min-support N] [--max-commit-files N] [--include-linked] [--limit N] [--format json|text]
eg query panic-reach      --graph <PATH>    [--repo <SELECTOR>] [--max-depth N] [--include-ambiguous] [--limit N] [--format json|text]
eg query panic-reach      --data-dir <DIR>  [--repo <SELECTOR>] [--max-depth N] [--include-ambiguous] [--limit N] [--format json|text]
eg query effects          --graph <PATH>    [--repo <SELECTOR>] [--kind process,network,fs_write,fs_read,env,clock,exit] [--also KIND=PATH]... [--under <PREFIX>] [--from <SYMBOL> [--max-depth N] [--include-ambiguous]] [--include-tests] [--limit N] [--format json|text]
eg query effects          --data-dir <DIR>  [--repo <SELECTOR>] [--kind process,network,fs_write,fs_read,env,clock,exit] [--also KIND=PATH]... [--under <PREFIX>] [--from <SYMBOL> [--max-depth N] [--include-ambiguous]] [--include-tests] [--limit N] [--format json|text]
eg query async-blocking   --graph <PATH>    [--repo <SELECTOR>] [--under <PREFIX> | --entry <SYMBOL>] [--kind block_on,sleep,process,network,fs_write,fs_read] [--also KIND=PATH]... [--max-depth N] [--include-ambiguous] [--include-tests] [--limit N] [--format json|text]
eg query async-blocking   --data-dir <DIR>  [--repo <SELECTOR>] [--under <PREFIX> | --entry <SYMBOL>] [--kind block_on,sleep,process,network,fs_write,fs_read] [--also KIND=PATH]... [--max-depth N] [--include-ambiguous] [--include-tests] [--limit N] [--format json|text]
eg query lock-order       --graph <PATH>    [--repo <SELECTOR>] [--under <PREFIX>] [--lock <NAME|RECORD_ID>] [--verdict cycle,relock,same_declaration,consistent] [--max-depth N] [--include-ambiguous] [--include-tests] [--edition 2021|2024] [--limit N] [--format json|text]
eg query lock-order       --data-dir <DIR>  [--repo <SELECTOR>] [--under <PREFIX>] [--lock <NAME|RECORD_ID>] [--verdict cycle,relock,same_declaration,consistent] [--max-depth N] [--include-ambiguous] [--include-tests] [--edition 2021|2024] [--limit N] [--format json|text]
eg query who-matches <ENUM> --graph <PATH>    [--repo <SELECTOR>] [--under <PREFIX>] [--outcome absorbed,unclear,returns_error,panics,unmatched,stops_compiling] [--names <VARIANT>] [--include-tests] [--limit N] [--format json|text]
eg query who-matches <ENUM> --data-dir <DIR>  [--repo <SELECTOR>] [--under <PREFIX>] [--outcome absorbed,unclear,returns_error,panics,unmatched,stops_compiling] [--names <VARIANT>] [--include-tests] [--limit N] [--format json|text]
eg query dropped-errors   --graph <PATH>    [--repo <SELECTOR>] [--under <PREFIX>] [--effect fs_write,process,network,fs_read,fs_remove] [--loss silent|replaced] [--from <SYMBOL>] [--max-depth N] [--include-ambiguous] [--include-tests] [--limit N] [--format json|text]
eg query dropped-errors   --data-dir <DIR>  [--repo <SELECTOR>] [--under <PREFIX>] [--effect fs_write,process,network,fs_read,fs_remove] [--loss silent|replaced] [--from <SYMBOL>] [--max-depth N] [--include-ambiguous] [--include-tests] [--limit N] [--format json|text]
eg query test-hazards     --graph <PATH>    [--repo <SELECTOR>] [--hazard env_write,network,sleep,random,clock,env_read,process] [--also HAZARD=PATH]... [--under <PREFIX>] [--test <NAME>] [--max-depth N] [--include-ambiguous] [--limit N] [--format json|text]
eg query test-hazards     --data-dir <DIR>  [--repo <SELECTOR>] [--hazard env_write,network,sleep,random,clock,env_read,process] [--also HAZARD=PATH]... [--under <PREFIX>] [--test <NAME>] [--max-depth N] [--include-ambiguous] [--limit N] [--format json|text]
eg query call-habits      --graph <PATH>    [--repo <SELECTOR>] [--under <PREFIX>] [--min-support N] [--min-confidence PERCENT] [--limit N] [--format json|text]
eg query call-habits      --data-dir <DIR>  [--repo <SELECTOR>] [--under <PREFIX>] [--min-support N] [--min-confidence PERCENT] [--limit N] [--format json|text]
eg query hash-order       --graph <PATH>    [--repo <SELECTOR>] [--under <PREFIX>] [--from <NAME|RECORD_ID>] [--max-depth N] [--include-ambiguous] [--include-tests] [--include-unclear] [--limit N] [--format json|text]
eg query hash-order       --data-dir <DIR>  [--repo <SELECTOR>] [--under <PREFIX>] [--from <NAME|RECORD_ID>] [--max-depth N] [--include-ambiguous] [--include-tests] [--include-unclear] [--limit N] [--format json|text]
eg query stale-mentions   --graph <PATH>    [--repo-path <DIR>] [--repo <SELECTOR>] [--under <PREFIX>] [--exclude <PREFIX>]... [--limit N] [--format json|text]
eg query stale-mentions   --data-dir <DIR>  [--repo-path <DIR>] [--repo <SELECTOR>] [--under <PREFIX>] [--exclude <PREFIX>]... [--limit N] [--format json|text]
eg query unsafe-reach     --graph <PATH>    [--repo <SELECTOR>] [--max-depth N] [--include-ambiguous] [--limit N] [--format json|text]
eg query unsafe-reach     --data-dir <DIR>  [--repo <SELECTOR>] [--max-depth N] [--include-ambiguous] [--limit N] [--format json|text]
eg query conflicts <SCOPE> --graph <PATH>   [--repo <SELECTOR>] [--include-resolved] [--format json|text]
eg query conflicts <SCOPE> --data-dir <DIR> [--repo <SELECTOR>] [--include-resolved] [--format json|text]
eg query producer-drift   --graph <PATH>   [--repo <SELECTOR>] [--format json|text]
eg query since --tx-after <RFC3339> --graph <PATH> [--domain <DOMAIN>]... [--repo <SELECTOR>] [--limit N] [--format json|text]
eg query since --tx-after <RFC3339> --data-dir <DIR> [--domain <DOMAIN>]... [--repo <SELECTOR>] [--limit N] [--format json|text]
```

`--data-dir` can also name the store of `eg serve --engine`. The lanes about the
structure of the code read it, and the others say that they do not yet:
[lanes.md](../schema/lanes.md).

Evidence-backed audit subcommands have their own pages:

- `eg query context` — evidence-backed context for a **symbol** (issue #38).
- `eg query since` — transaction-time **delta feed** for resuming and swarm agents ([since.md](since.md), issue #197).
- `eg query semantic-context` — **natural-language query → evidence-backed
  context** for the top-N semantic matches in one call
  ([semantic-search-guidance.md](semantic-search-guidance.md), issue #90).
- `eg query task` — evidence for a **task** ([task-queries.md](task-queries.md), issue #48).
- `eg query bench` — the latest captured criterion **benchmark run** for a
  benchmark id, symbol, or file, with a citable handle
  ([query-bench.md](query-bench.md), issue #237).
- `eg query memory` — audit the evidence behind one **agent-authored memory
  claim** ([memory-audit.md](memory-audit.md), issue #64).
- `eg query semantic-memory` — recall prior **agent memory by meaning** with
  provenance, trust-separated from code
  ([semantic-memory-recall.md](semantic-memory-recall.md), issue #91). Supports
  recall-time filtering of superseded and contradicted memories
  ([recall-supersession.md](recall-supersession.md), issue #92), and
  recall-time collapse of near-duplicate observations via `--collapse`
  (issue #163).
- `eg query failures` — **prior failed attempts** linked to a code or task
  handle ([failure-history.md](failure-history.md), issue #63).
- `eg query failure-hotspots` — **code targets ranked by repeated
  agent-failure density** across all imported runs, the store-wide complement
  to `eg query failures` ([failure-hotspots.md](failure-hotspots.md), issue
  #254).
- `eg query belief-timeline` — the **agent-belief timeline for one code
  target**: every live agent-authored `Observation`/`Decision`/`Failure`
  citing it, oldest to newest, each carrying a machine-readable status
  (`current` | `superseded` | `contradicted`) and its forward
  record — statuses replayed from author-written supersession/contradiction
  data, never a judgment about which belief is true
  ([belief-timeline.md](belief-timeline.md), issue #235).
- `eg query diagnostics` — **extractor-coverage-gap diagnostics** — the
  extractor's self-declared blind spots (unsupported macro invocations,
  unresolved call/dispatch stubs) as citable `Diagnostic` rows, one per gap,
  with no scan or recompute ([diagnostics.md](diagnostics.md), issue #246).
- `eg query change-impact` — **graph-derived impact leads** grouped by relation
  for a symbol or file handle, for blast-radius triage before editing
  ([change-impact.md](change-impact.md), issue #76).
- `eg query transitive-callers` — the **transitive inbound-reachable set** of a
  symbol with one concrete connecting call path per row, bounded by
  `--max-depth`, deterministic under cycles, honoring `--at`/`--as-of`
  temporal views, with `CALLS` resolution labels propagated along each path
  ([transitive-callers.md](transitive-callers.md), issue #139).
- `eg query tests` — the **tests that exercise a symbol**: walks inbound
  `CALLS` edges and reports every extractor-stamped test symbol that can reach
  the target — `direct` when the test calls it itself, `transitive` when it
  reaches it through other callers (non-test callers are traversed but never
  reported). Rows are reachability leads, not proof of coverage
  ([tests.md](tests.md), issue #126).
- `eg query transitive-callees` — the **transitive outbound-reachable set** of a
  symbol (its callees/dependencies) with one concrete connecting dependency
  path per row, bounded by `--max-depth`, deterministic under cycles, honoring
  `--at`/`--as-of` temporal views, with an explicit `unresolved` category and
  `CALLS` resolution labels propagated along each path — the outbound mirror of
  `eg query transitive-callers` ([transitive-callees.md](transitive-callees.md),
  issue #253).
- `eg query diagram` — a symbol's **local call neighborhood as a citable
  diagram** (Mermaid by default, or Graphviz DOT): direct callers, direct
  callees, and the containing file/module over the closed
  `CALLS`/`DEFINES`/`CONTAINS`/`IMPORTS` vocabulary, bounded by `--depth` and
  `--max-nodes`, with explicit truncation diagnostics, deterministic ordering,
  and a stable-record-ID legend — honoring `--at`/`--as-of` temporal views
  ([diagram.md](diagram.md), issue #228).
- `eg query deps` — the **direct outbound dependencies** of a symbol — what it
  calls, implements, imports, and references — labeled by edge type, with
  unresolved targets as an explicit category, honoring `--at`/`--as-of`
  temporal views ([deps.md](deps.md), issue #123).
- `eg query deltas` — **symbol- and file-level changes between two commits**,
  grouped by stable change class with citable handles
  ([deltas.md](deltas.md), issue #118).
- `eg query coupling` — the files that **historically changed in the same
  commits** as a target file, ranked by a documented normalized coupling
  strength with a minimum-support threshold; historical co-change leads,
  never dependency proof ([coupling.md](coupling.md), issue #153).
- `eg query lifeline` — **one symbol's full evolution timeline** across commit
  history: introduced, each modifying commit with its drift record, removal
  and reintroduction, as newline-delimited JSON events
  ([lifeline.md](lifeline.md), issues #96, #215).
- `eg query origin` — **the commit that introduced one symbol, plus the
  project-graph PR / issue / review records whose `merge_commit_sha`
  byte-equals that commit**: deterministic SHA-equality linking only, no
  fuzzy matching, no live GitHub calls; degrades to a commit-only answer
  with a `github_import_absent` note when the store has no GitHub import
  ([origin.md](origin.md), issue #159).
- `eg query public-api` — the crate's **externally-reachable public API
  surface** from recorded visibility and module containment, re-exports
  included, trapped `pub` items excluded
  ([public-api.md](public-api.md), issue #213).
- `eg query undocumented` — **externally-reachable public symbols with no
  recorded doc comment**, each row carrying citable evidence;
  presence/absence only, never doc quality
  ([undocumented.md](undocumented.md), issue #257).
- `eg query ownership` — **per-file authorship aggregates with a primary
  owner and bus-factor signal** from a history store: ranked ownership
  shares, deterministic tie-breaks, `--at`/`--as-of` time travel, and an
  explicit empirical-not-declared boundary
  ([ownership.md](ownership.md), issue #245).
- `eg query error-owners` — **route a runtime error signature to its likely
  owners**: follows the signature's `resolved`/`path_only` frames to the files
  they land in and weights each author's ownership share by the frames that
  landed there; scores are triage routing leads, never blame
  ([error-owners.md](error-owners.md)).
- `eg query hot-paths` — **list span signatures by p95, error rate or
  count** over a window of hourly span rollups, or compare two releases
  symbol by symbol to see what got slower; percentiles come from merged
  histograms ([hot-paths.md](hot-paths.md), ADR spans-in-the-index).
- `eg query drift-reach` (needs drift records from an external producer) — **rank drifted symbols by how many callers their
  drift reaches**: `max_drift_score × transitive_caller_count` over a
  HEAD-anchored caller walk, with the nearest callers to re-test first; rows
  are re-test prioritization leads, never proof of breakage
  ([drift-reach.md](drift-reach.md)).
- `eg query load-bearing` — **rank files by how much of the codebase rests
  on them**: `lines × fan_in_files`, where fan-in counts distinct other files
  with a resolved code-dependency edge into the file; `--by` ranks by lines,
  bytes, symbols or fan-in instead. HEAD-anchored by default; rows are
  orientation leads, never proof of breakage
  ([load-bearing.md](load-bearing.md)).
- `eg query stability` — **is the weight in the right place?** Martin's
  package metrics per file: instability `Ce / (Ca + Ce)` from distinct
  cross-file dependency edges, abstractness from the share of trait /
  interface types, distance from the main sequence and a zone (`pain`,
  `uselessness`, `main_sequence`, `isolated`), plus Stable Dependencies
  Principle violations (a stable file depending on a less stable one).
  HEAD-anchored by default; test code left out unless `--include-tests`;
  rows are leads, never proof ([stability.md](stability.md)).
- `eg query unreferenced` — symbols with **no recorded inbound reference
  edges**, as prune-triage leads with citable handles — never proof of dead
  code ([unreferenced.md](unreferenced.md), issue #113).
- `eg query dead-code` — **dead-code triage candidates**: symbols with **zero
  incoming `CALLS` edges** (plus one-hop dead clusters), excluding recognized
  non-call entry points (`#[test]`/`#[bench]`, `#[no_mangle]`/`#[export_name]`,
  binary `fn main`) and the externally-reachable public surface — every row
  labeled `candidate` with the soundness boundary in the response metadata
  ([dead-code.md](dead-code.md), issue #240).
- `eg query deprecated-symbols` — **`#[deprecated]` symbols with their
  still-resolvable `CALLS` call sites** as a migration worklist: verbatim
  bounded `deprecated_since`/`deprecated_note` payloads, citable handles on every row and call
  site, unresolved call edges cited under a coverage field, code facts only
  ([deprecated-symbols.md](deprecated-symbols.md), issue #249).
- `eg query redaction-audit` — resting-store **secret sweep**: every persisted
  queryable string field across all domains (including code-graph symbol
  bodies, which the write gate never sees) checked against known token
  patterns plus a documented Shannon-entropy + length threshold;
  advisory findings citing (`record_id`, `field_path`,
  `classification`, `hash_prefix`) — never raw values; exit 3 on findings,
  0 clean ([redaction-audit.md](redaction-audit.md), issue #244).
- `eg query trust-audit` — producer **trust-class audit**: every persisted
  node, edge, and tombstone checked against the node-kind → producer-trust-class
  contract — deterministic code-fact kinds may only be written by deterministic
  producers, agent-authored kinds only by agent producers; each violation is a
  citable JSON record (`record_id`, `kind`, `producer_kind`, handle/span, the
  broken rule), a clean store is an explicit `ok:true` with counted totals;
  exit 0 either way ([trust-audit.md](trust-audit.md), issue #236).
- `eg query blind-spots` — code targets (symbols and/or files) with **zero
  cross-domain evidence** into the agent-memory, verification, or project
  domains, ranked riskiest-first by inbound structural reference count —
  the inverse question: which code does the graph know nothing about
  ([blind-spots.md](blind-spots.md), issue #265).
- `eg query track-record` (alias `eg query agents`) — **per-agent track
  record** over the downstream fate of agent-authored observations:
  observations written, promotion outcomes by terminal verdict,
  superseded observations, and linked verification outcomes — deterministic,
  trust-separated, every nonzero bucket citing resolvable handles
  ([agent-track-record.md](agent-track-record.md), issue #262).
- `eg query churn` — rank Git-tracked files by **change frequency** across the
  commit history captured by `eg scan-history`, for hotspot triage
  ([churn.md](churn.md), issue #128).
- `eg query clones` — group **exact-duplicate Rust symbol bodies** into citable
  clone classes by normalized-body content hash, so a fix or extraction lands
  on every copy of duplicated logic ([clones.md](clones.md), issue #216).
- `eg query near-clones` — pair **Rust functions whose bodies are almost the
  same** (renamed or lightly edited copies that `clones` cannot see): exact
  Jaccard over 5-token Tree-sitter shingles, `--rename-insensitive` for
  Type-2 copies; byte-identical pairs are counted, not listed. `--families`
  groups the pairs into clone families ranked by removable tokens and names
  each family's most divergent copy ([near-clones.md](near-clones.md)).
- `eg query rename-slips` — point at the **identifier a copy-paste forgot to
  rename** (CP-Miner style): in Rust functions with the same token shape, a
  position where one copy breaks the renaming it follows everywhere else.
  Role- and binding-aware, ranked by how many other copies corroborate it;
  deliberate argument swaps are marked `reciprocal_token_index`
  ([rename-slips.md](rename-slips.md)).
- `eg query clone-divergence` — the **missed-fix lead**: over a
  `scan-history` store, the near-clone pairs at the current commit
  ranked by the commits that edited one twin and not the other (lone edits),
  with the pair similarity before and after each. A lone edit that split
  twins identical apart from their names ranks first; pairs edited only
  together are counted as lockstep ([clone-divergence.md](clone-divergence.md)).
- `eg query hidden-coupling` — the **coupling the graph cannot show**: over
  a `scan-history` store, file pairs that keep changing in the same commits
  while no direct code edge links them at HEAD (a format and its parser, a
  table and its mirror). Merges, root/window-start commits and bulk commits
  are skipped and counted; ranked by Jaccard strength
  ([hidden-coupling.md](hidden-coupling.md)).
- `eg query complexity` — rank Rust callable symbols by **deterministic
  structural complexity** (`1 + decision points` in the item's own body),
  highest first, for hotspot triage. A source-derived code fact, never agent
  confidence; the complexity half of the CodeScene-style hotspot pair whose
  other half is churn ([complexity.md](complexity.md), issue #162).
- `eg query hotspots` — the **churn x complexity fusion** at symbol
  granularity: over a `scan-history` store, each live Rust callable scores
  the commits that changed its body times its complexity at the newest
  indexed commit, with the complexity it was introduced at and the growth
  since. Unchanged and deleted code never ranks ([hotspots.md](hotspots.md)).
- `eg query panic-reach` — rank **public entry points by the production
  panic sites they can reach**: joins the unwrap/expect (#223) and panic-macro
  (#210) inventories with the public API surface (#213) through outbound
  resolved `CALLS` edges, with the nearest site and a witness call chain per
  entry point ([panic-reach.md](panic-reach.md)).
- `eg query effects` — **which functions touch the outside world?** Every
  Rust function whose source starts a process, opens a socket, writes or reads
  files, uses the environment, reads a clock or exits, proven through the
  file's imports; `--from` keeps what one function can reach, with a witness
  call chain ([effects.md](effects.md)).
- `eg query async-blocking` — **which async functions stop their executor
  thread, and through which calls?** Every call in async Rust code that sleeps,
  waits for a child process, a socket or a file, or nests a `block_on`, itself
  or several synchronous calls down, with a witness call chain. Calls inside
  `spawn_blocking` are counted, not listed. `--entry` asks the same of one
  synchronous function ([async-blocking.md](async-blocking.md)).
- `eg query lock-order` — **which locks are taken while another one is held,
  and which of those orders can deadlock?** Every order of two declared locks
  in Rust code, itself or several calls down, with a witness call chain; orders
  that lead back to their first lock are a cycle, and taking the same lock
  twice is a `relock` ([lock-order.md](lock-order.md)).
- `eg query who-matches` — **what happens when this enum gets one more
  variant?** Every place that tells its values apart: a `match` that stops
  compiling, and those that say nothing, because a catch-all arm takes the new
  variant or `matches!`, `if let` and `==` say no
  ([who-matches.md](who-matches.md)).
- `eg query dropped-errors` — **which code throws an error away, and what was
  the failed call doing?** `let _ = save(..)`, `.ok()`, `unwrap_or_default()`,
  `Err(_) => {}` and the like, kept when the call writes or reads files, starts
  a process or opens a socket, itself or several calls down, with a witness
  call chain. `--from` keeps what one function can swallow
  ([dropped-errors.md](dropped-errors.md)).
- `eg query test-hazards` — **which tests can reach a source of flakiness?**
  Every Rust test from which the call graph reaches a clock, a sleep, a random
  value, a socket, the process environment or a child process, with a witness
  call chain; `sources` ranks those calls by the tests that share them, and
  `--test` explains one test by the name CI prints
  ([test-hazards.md](test-hazards.md)).
- `eg query call-habits` — **which functions skip a call their peers always
  make?** Learns from the call graph which calls travel together, and names the
  callers that leave one out, with the peers to compare them to
  ([call-habits.md](call-habits.md)).
- `eg query hash-order` — **where can hash iteration order reach a result?**
  Every Rust function that collects, prints, picks or breaks a tie in the
  random order of a `HashMap` or `HashSet` without sorting; `--from` keeps what
  one function can reach, with a witness call chain
  ([hash-order.md](hash-order.md)).
- `eg query stale-mentions` — **which docs and comments still name deleted
  code?** The backticked names in the working tree's Markdown and comments whose
  symbol or file the graph recorded and the current code no longer has, with the
  removing commit and where the name lives now
  ([stale-mentions.md](stale-mentions.md)).
- `eg query unsafe-reach` — rank **public entry points by the `unsafe` code
  they can reach, safe wrappers first**: joins the unsafe-site inventory
  (#222) with the public API surface (#213) through the same walk as
  `panic-reach`, labelling each row `safe_wrapper` or `unsafe_api`
  ([unsafe-reach.md](unsafe-reach.md)).
- `eg query conflicts` — surface **recorded contradicting observations on a
  shared code target**: the pairs of agent claims, verification executions,
  and user-context records joined by `CONTRADICTS` edges within a symbol /
  file / subsystem scope. Code facts are never a party; superseded conflicts
  are marked `resolved` and excluded unless `--include-resolved` is passed
  ([conflicts.md](conflicts.md), issue #232).
- `eg query session` — **retrace one agent session's** deterministic footprint
  (files/symbols touched), agent-authored claims (observations, failures),
  produced artifacts, and linked verification evidence, with a
  `verification_status` derived only from verification-domain evidence — never
  from agent prose. No footprint found is not evidence the run did nothing
  ([session-retrospective.md](session-retrospective.md), issue #259).
- `eg query producer-drift` — **producer-identity drift** between stored
  records and the running binary: which records a re-extraction with the
  installed grammar/extractor versions could change, grouped by producer
  signature, with legacy and non-code producers bucketed separately
  ([producer-drift.md](producer-drift.md), issue #234).
- `eg query cycles` — **dependency cycles among files** over resolved
  `CALLS` edges and unambiguous imports, each with its ordered closing path
  and citable evidence, optionally scoped to one node for the pre-refactor
  check ([cycles.md](cycles.md), issue #138).

- `eg query at` — resolve a **`file:line` location to its smallest enclosing
  code symbol**, with the enclosing chain reported outermost → innermost
  ([below](#eg-query-at), issue #151).

- `eg query locate` — resolve a **`file:line` position to its innermost symbol
  *and* that symbol's trust-separated `eg query context` bundle** (source facts,
  observations, project state, artifacts, verification evidence) in one call —
  positional entry into the evidence graph without a name guess
  ([below](#eg-query-locate), issue #212).

- `eg query manifest-deps` — every **directly-declared Cargo dependency** with its
  declared requirement, lockfile-resolved version (or a documented unresolved
  marker), declaring package, and manifest handle; `--name` answers the
  direct "do we depend on X?" lookup
  ([manifest-deps.md](manifest-deps.md), issue #180).

- `eg query advisories` — which **locked direct dependencies carry a RustSec
  advisory** in a local advisory-db checkout, ranked by exposure
  (`affected_function_called` first) with the import and call sites behind it
  ([advisories.md](advisories.md)).

- `eg query advisory-paths` — which **transitive `Cargo.lock` packages carry a
  RustSec advisory**, the shortest chain from each direct dependency that pulls
  one in, ranked by whether the code names that direct dependency
  (`via_referenced_dependency` first) ([advisory-paths.md](advisory-paths.md)).

Most subcommands accept exactly one input source:

- `--graph <PATH>` — read from a JSONL file produced by `eg scan` or `eg scan-history`.
- `--data-dir <DIR>` — read from an embedded `AletheiaDB` store populated by `eg ingest --adapter embedded`. Requires the `embedded-aletheiadb` feature (enabled by default). Providing both `--graph` and `--data-dir` is an error.

A `--data-dir` that is not a store is refused before any lookup: exit `1`,
nothing on stdout, and one line on stderr that names the cause and the remedy.
It is never answered as `no_match` or as an empty result.

| `--data-dir` names | Stderr |
|--------------------|--------|
| nothing | `error: embedded store not found at <path> - run ...` |
| an empty folder | `error: embedded store at <path> is empty - run ...` |
| a folder with a store in its `.egregore`, such as the repository root | `error: <path> is not an embedded store (...) - the store is inside it: pass ...` |
| any other folder without a `wal` or `indexes` folder | `error: <path> is not an embedded store (...) - run ...` |

`eg query semantic`, `eg query semantic-context`, `eg query semantic-memory`, and `eg query similar` accept **only** `--data-dir`. The store must additionally have been populated with the `--embed` flag (`eg ingest --adapter embedded --data-dir <DIR> --embed`); a store without embeddings returns no results — except `eg query semantic-memory --collapse`, which degrades to normalized-text equality clustering over every recallable memory record without loading a model (issue #163). `eg query semantic` returns only deterministic **code** hits; `eg query semantic-memory` returns only **agent-authored** memory hits — the two are never blended (issue #91). `eg query similar` returns only **code** hits (symbol/file nodes) ranked against the anchor's stored embedding — it never loads a model and never embeds the handle (issue #154). `eg query semantic-context` follows the `eg query context` no-match convention: on no semantic hit clearing `--min-score` it prints `{"ok":false,"error":{"code":"no_match",...}}` to **stdout** and exits `2`.

### Subsystem scoping — `eg query semantic --under <PREFIX>` (issue #198)

`eg query semantic` accepts an optional `--under <PREFIX>` flag that scopes the
result set to a repo-relative directory prefix, so an agent working inside a
known subsystem retrieves concept-matched code only from that subsystem instead
of hand-filtering crate-wide hits. It reuses the same **segment-aware** prefix
matcher as `eg query subsystem` (issue #83):

- **Segment-aware, no prefix bleed** — `--under src/alpha` returns hits whose
  `repo_relative_path` is under `src/alpha/` but never under `src/alphabet/`.
  The trailing-slash and bare forms resolve identically (`src/alpha` ==
  `src/alpha/`).
- **Filtered before `--limit`** — scoping is applied to the full candidate pool
  *before* the top-N cap, so `--limit N` returns the N best **in-subsystem** hits
  rather than N global hits filtered down to fewer. Ordering is deterministic
  (score descending, then record ID ascending); re-running an identical scoped
  query against an unchanged store produces byte-identical output.
- **Composes with `--repo` and `--limit`** — repository scoping and subsystem
  scoping stack; both apply before truncation.
- **Per-record shape is unchanged** — scoping changes *which* records appear, not
  the per-record JSON contract (`record_id`, `score`, `name`,
  `repo_relative_path`, `span`).
- **Local only** — `--under` is a local-CLI surface for this slice and cannot be
  combined with `--daemon` (clap rejects the combination); daemon/MCP exposure of
  scoped retrieval is owned by other issues.

Outcomes:

- A **malformed/empty** prefix (empty, or nothing left after stripping trailing
  slashes) prints a stable `{"ok":false,"error":{"code":"malformed_under_prefix",...}}`
  diagnostic to **stdout** and exits `1` — an empty prefix is never silently
  reported as success.
- A **valid** prefix that matches zero embedded nodes prints a distinct
  `scoped to '<prefix>', no matches …` message to **stderr** and exits `2` — this
  outcome is worded distinctly from the `no results — store may not have
  embeddings` message so an agent can tell "nothing under this prefix" apart from
  "this store has no semantic index".

### Recall-time observation collapse — `eg query semantic-memory --collapse` (issue #163)

`eg query semantic-memory --collapse` groups near-duplicate observations into
clusters and returns **one representative row per cluster** instead of every
row, so a session that re-learned the same lesson five times costs one row
instead of five. The answer starts with a JSON envelope naming the requested
mode, the actual mode, the similarity threshold, and the source/representative
counts, followed by one compact row per representative.

- **Flag**: `--collapse`. Without it the recall answer is byte-for-byte
  unchanged (existing exit-2 contract preserved).
- **Eligibility** (conservative): agent-authored observation-class records
  (`Observation`/`Decision`/`Failure`) sharing the **same primary cited code
  target** — the deterministically resolved `OBSERVES` / `MENTIONS_SYMBOL`
  target, honoring both inline evidence links and standalone outgoing edges.
  `as_of_commit` is part of the target identity, so the same record cited at
  two commits never merges. A record citing no code target is always its own
  singleton; an agent-authored observation never merges with a deterministic
  code fact.
- **Modes** (`--collapse-mode auto|embedding-cosine|normalized-text`):
  `embedding-cosine` reuses the **stored** vectors (cosine similarity, no
  re-embedding; a missing vector fails closed to singleton behavior);
  `normalized-text` clusters on case-folded, whitespace-collapsed equality of
  the stored (redacted) body text and never loads a model. `auto` (default)
  picks `embedding-cosine` when the store has a loaded vector index and
  degrades to `normalized-text` when the store was never embedded — so
  `--collapse` works on a store without embeddings while plain recall still
  exits 2 there. An unreadable (damaged) index is refused, not degraded over.
- **Threshold** (`--similarity-threshold <F>`, `[0.0, 1.0]`, pinned default
  `0.85`, echoed in the envelope; ignored by normalized-text equality).
  Raising it monotonically refines the partition — clusters only split, never
  merge; lowering it monotonically coarsens it.
- **Representative order** (total): highest confidence, then earliest
  `observed_at`, then lexicographically smallest record ID — the documented
  total order for issue #163. The representative is a real stored record with
  its provenance (`agent_id`, `session_id`, `observed_at`, `confidence`,
  `evidence_links`) intact.
- **Member fields**: every representative row carries `cluster_size`, the
  complete `member_ids` list (representative first, the rest in
  representative order), `cluster_observed_at_min` /
  `cluster_observed_at_max`, and a `trust_spread` histogram over the #114
  trust classes of its members. Collapsing happens **before** `--limit` is
  applied, so the limit bounds representatives, not source rows.
- **Read-only**: nothing is rewritten, merged, or deleted; the store
  fingerprint is identical before and after.

This is recall-time presentation, not persistence. It differs from the three
adjacent dedupe surfaces on purpose:

- **#94** (composition-health measurement) *measures* the store's
  composition health and explicitly never collapses anything; `--collapse`
  groups recalled observations without measuring the store.
- **#131** (budget-fit packing) fits an answer to a token budget but
  collapses nothing — a budget filled with restatements is still wasted
  tokens; `--collapse` is the upstream pre-pass that makes a budgeted pack
  go further, and it never enforces a token ceiling itself.
- **#92** (supersession flagging via `--supersession` /
  [recall-supersession.md](recall-supersession.md)) flags superseded or
  contradicted records and filters *which* records are recalled;
  `--collapse` groups the recalled ones. A cluster may mix trust classes
  and reports that mix in `trust_spread`.

### Similar-symbol search — `eg query similar <HANDLE>` (issue #154)

`eg query similar` answers "which code does the same thing as this symbol?"
— the reuse lookup. It ranks the symbol/file nodes most similar to an
existing symbol by cosine similarity of **stored** embeddings and returns the
top `--limit` (default 10) as `SemanticResult` rows.

- **Handle**: a qualified symbol name (`nested::Widget::new`) or a
  `record_id` (`codegraph:v1:…`). An exact `record_id` wins over a name; a
  name shared by several live nodes is an error listing every candidate
  `record_id` (`ambiguous_symbol_handle`) — never a guess.
- **No model, no re-scan**: the anchor's already-stored embedding is the
  query vector. The lane never loads an embedding model, never touches the
  network, and never re-embeds the corpus — so there is no model-identity
  gate (unlike `eg query semantic`, issue #104).
- **Never self**: the anchor is always excluded from its own answer.
- **Floor**: only candidates scoring strictly above `0.0` cosine count as
  similar; orthogonal or opposed vectors are not reuse candidates.
- **Order** (total, issue #199): score descending, then `record_id`
  ascending — byte-stable across repeated runs on an unchanged store.
- **Rows** follow the semantic-result citation contract: `record_id`,
  `name`, `repo_relative_path`, `span`, `score` (plus repository
  attribution and the confidence band).
- **Exit codes**: `0` — at least one similar node; `1` — malformed,
  unresolvable, or ambiguous handle, anchor without a stored embedding
  (`anchor_not_embedded`), or a store ingested without `--embed`
  (`semantic_index_absent`); `2` — the anchor resolved and is embedded, but
  no other node scored above the floor (`no_similar_matches`, stderr only,
  stdout empty).

```text
eg query similar nested::Widget::new --data-dir .egregore --limit 5
```

## Capability manifest (`eg query lanes`, issue #251)

`eg query lanes [--format json|text]` emits the machine-readable capability
manifest: a deterministic JSON catalog of every public query lane (stable id,
one-line purpose, required inputs, store mode, answer trust classes,
citation-handle flag, freshness semantics). Local and pure — no network, no
ingested store, no project config. See [query-lanes.md](query-lanes.md).

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | At least one result was found and printed. |
| `1` | An error occurred (missing file, malformed JSONL, ambiguous commit prefix, unknown/ambiguous repository selector, ambiguous unscoped repository collision). A single-line message is written to stderr. No partial JSON appears on stdout. |
| `2` | No match found. A single-line message is written to stderr. Stdout is empty. (Exception: `eg query resolve` reports a dangling handle as a structured `dangling_handle` JSON envelope on stdout — see the read-back citation contract below.) |
| `141` | Stdout's reader closed early (`eg query … \| head`). Nothing is written to stderr; the rows the reader took were already printed. Applies to every `eg`/`egregore` command (`src/broken_pipe.rs`). |

### Deleted code on `no_match` (#756)

`eg query context` and `eg query failures` answer about the code at `HEAD`, so
a handle to deleted code exits `2`. The error object then also carries
`deleted`: one row per deleted record with its last `repo_relative_path`,
`span` and `git_commit`, `"status": "deleted"`, and the `deletion` object of
`eg query symbol` (`basis`, and `deleted_in_commit` when a commit removed it).
A moved file reads the same way: the old path was deleted by the commit that
moved it. No `deleted` field means that the store never held such code. With
`--all-history` the old versions are the answer, so nothing is marked. The MCP
tools `symbol_context` and `failure_history` add the same rows.

### Bare-name suggestions on `no_match` (Wayfinder)

Stored symbol names are qualified: Rust symbols carry their module path
(`a::leaf`), Python / TypeScript / Go symbols their dotted module path
(`pkg.mod.baz`). The name an agent reads in source (`fn leaf`) is therefore
not an exact symbol name, and the symbol-handle lanes answer `no_match`.

When the handle is a **bare** name (no `::`, `.`, `/`, `:` or whitespace) and
live, in-scope symbols are named `<qualifier>::<handle>` or
`<qualifier>.<handle>`, the `no_match` error object also carries:

| Field | Meaning |
|-------|---------|
| `suggestions` | At most 10 rows of `record_id`, `name`, `repo_relative_path`, `file_span_handle`, ordered by `(name, repo_relative_path, start_line, record_id)`. Each `name` and `record_id` resolves on a re-run. |
| `suggestions_total` | Every matching live symbol, including rows past the cap. |
| `hint` | The remedy: names are module-qualified, re-run with a suggested name or `record_id`. On `query context`, whose positional argument is a name only, the hint says to keep the name and pass `--candidate <record_id>`. |

The code stays `no_match` and the exit stays `2`; a suggestion is never
applied for the caller (ADR 0007). A qualified, path, or record-ID handle, a
name nothing ends in, and a `stale_handle` keep the envelope they had, so
"exists under a qualified name" and "exists nowhere" are now distinguishable.
Lanes: `context`, `change-impact`, `blast-radius` (CLI and the MCP tool),
`transitive-callers`, `transitive-callees`, `deps`, `tests`, `diagram`,
`failures`, `belief-timeline`, `path` (per endpoint) and `who-constructs`.
Over `--graph`, a bare-name miss on the `.idx` fast path re-reads the whole
graph so the suggestions match the cold read.

```text
$ eg query change-impact leaf --graph graph.jsonl ; echo $?
{"error":{"code":"no_match","handle":"leaf","hint":"…","suggestions":[{"file_span_handle":"src/a.rs:2-2","name":"a::leaf","record_id":"codegraph:v11:…","repo_relative_path":"src/a.rs"}],"suggestions_total":1},"ok":false}
2
```

## Read-back citation contract (`eg query resolve`, issue #160)

Query lanes that emit `record_id` handles (`query symbol`, `query file`,
`query semantic`, …) make a promise: the handle dereferences back to its
record. `eg query resolve` is the read half of that promise. It is read-only:
it never writes the store, never heals a handle, and never guesses.

### Verdicts (closed vocabulary)

| Verdict | Meaning |
|---------|---------|
| `valid` | The handle names a live record. With no temporal selector the answer's `repo_relative_path` and `span` are byte-identical to the cited row at the same commit. |
| `drifted` | The record exists at the pinned `--at`/`--as-of` snapshot but its cited coordinates or content differ from the current view — or it is gone there. Still a successful dereference: exit 0, with `current_repo_relative_path` / `current_span` disclosing where it lives now (absent when it is gone). |
| `dangling` | No record matches the id in the requested view. A structured `{"ok": false, "error": {"code": "dangling_handle", …}}` envelope on stdout, exit 2 — never a silent empty answer, never a fuzzy nearest-match guess. |

### What `drifted` compares

The verdict compares the identity-adjacent stored fields —
`repo_relative_path`, `span`, `signature`, `content_signature` — between the
pinned snapshot's record and the current view's record for the same id. The
stable id itself is deliberately excluded: symbol identity
([ADR-0004](../adr/0004-symbol-identity.md)) excludes span and content
precisely so an id survives coordinate/content changes, so comparing the
recomputed id would always agree with itself and could never report drift.

### Scope and errors

- Codegraph ids only (`codegraph:v<N>:<suffix>`). A malformed handle exits 1
  with a `malformed_handle` envelope; a well-formed handle from another id
  domain (`agent_memory:v1:…`, …) exits 1 with `unsupported_handle_domain`
  — refused explicitly, never misread as dangling. Out of scope: fuzzy
  recovery, migration/auto-healing, cross-store identity recovery.
- `--at` and `--as-of` are mutually exclusive; an ambiguous commit prefix or
  a malformed RFC 3339 instant exits 1. Both selectors reuse the
  `query symbol` temporal rules: the prefix-ambiguity check is
  repository-wide (never a guess), and `--as-of` picks the greatest valid
  time at or before the instant, skipping records without a parseable valid
  time.
- `--daemon` resolves through the daemon's `resolve_record` query verb, which
  computes the verdict server-side with the same selection and tombstone
  rules as the local lanes — including `--at`/`--as-of`. No client-side
  store copy is needed.
- Forget tombstones suppress the current view unless the record carries a
  temporal block (issue #231); repository-eviction tombstones suppress
  everywhere, including temporal snapshots (issue #472).
- The answer is deterministic: the same invocation against the same store
  bytes produces byte-identical output (covered by a round-trip test in
  `tests/integration/record_resolve.rs`).

## Output format

### `--format json` (default)

One JSON object per line (JSONL). Field names are stable across releases. Machine consumers should depend only on the fields documented here; additional fields may be added later.

### `--format text`

One human-readable line per result for terminal use. The exact format is not stable and must not be parsed by scripts.

---

## Answer completeness signal (issue #121)

Every `eg query` JSON answer carries a stable completeness signal on each
result row, so a machine consumer can tell a complete answer from one a cap or
a single-winner selection silently truncated.

| Field | Type | Always present | Description |
|-------|------|----------------|-------------|
| `result_complete` | boolean | yes | `true` when the printed row set is the complete match set — no cap or selection hid further rows. |
| `total_matches` | number | only when narrowed | Candidate count before the cap or selection narrowed the set. |
| `applied_limit` | number | only when narrowed | The cap that narrowed the set: the `--limit` value, or `1` for a single-winner selection. |

The rule is uniform across lanes: `result_complete` is `true` exactly when the
printed rows ARE the full match set. `total_matches` and `applied_limit` are
reported if and only if a cap or selection actually narrowed the set — their
presence is equivalent to `result_complete == false`. When the answer is
complete they are omitted; `result_complete` is the authoritative "more
available" signal, not the absence of the totals.

Lane semantics:

- `query drift --limit N`, `query semantic --limit N`, `query similar
  --limit N`: top-N cuts. `total_matches` counts the candidates before the
  cut (after repository scoping), `applied_limit` echoes the effective limit.
- `query symbol --at`, `query symbol --as-of`: single-winner selections. One
  version of the answered symbol is kept from `total_matches` versions;
  `applied_limit` is `1`. Two or more distinct same-named symbols are never
  narrowed — they exit `1` with `ambiguous_symbol` (ADR 0007).
- `query file`, uncapped `query symbol`, `query symbols`: exhaustive
  listings — `result_complete: true`, totals omitted.

The exit-2 no-match path prints no JSON answer at all (a single-line message
goes to stderr), so it cannot contradict the signal: a no-match outcome is
definitionally complete with zero total matches.

Over `--daemon`, the signal is stamped client-side from the pre-truncate pool
the daemon reports in the verb `page` envelope. A daemon predating this
signal reports no pool — then the rows carry no stamp rather than a guess.

Field names are stable across releases. Machine consumers should depend only
on the fields documented here; additional fields may be added later.

---

## Record budget (`--max-records`, issue #211)

The composite evidence answers — `eg query context`, `eg query memory`,
`eg query failures`, and `eg query change-impact` — accept `--max-records N`
to cap the total number of evidence records across every section of the
answer. This is a record budget, not a token budget: it bounds rows, and it
never re-ranks or paginates.

**Allocation.** Sections fill sequentially in envelope order (the order the
sections appear in the JSON envelope). Each section keeps the top-ranked
prefix of its already-deterministic ordering — `min(section length, remaining
budget)` — and the remainder flows to the next section. For `N >= 1`, an
evidence-bearing answer keeps at least one record; for `N = 0` every section
is emptied but the omissions are still reported.

**Omission accounting.** A section that keeps everything renders as the bare
record array, byte-identical to the un-budgeted answer. A section that loses
records renders as an object with the counts:

```json
"source_facts": {
  "returned": 2,
  "total": 5,
  "records": [ "...", "..." ]
}
```

`returned` is the kept prefix length, `total` is the section's natural
length, and `records` holds the kept rows. No record is ever silently
dropped. A naturally-empty section keeps its old shape (omitted when the
field is `skip_serializing_if`-gated); a non-empty section budgeted to zero
renders `{"returned": 0, "total": N, "records": []}`, which is
distinguishable from true absence.

**Envelope counts.** For envelopes that already carry `page` (`memory`,
`failures`, `change-impact`), the top-level `page.returned` is the number of
records kept across all sections, and `page.has_more` is `true` when the
budget omitted anything. (`context` has no `page` envelope; its sections
report their own `returned`/`total`.) Budgeting never changes found/no-match
status or exit codes: a match with all records budgeted away still exits `0`,
and a no-match still exits `2`.

Omitted for brevity: `eg query change-impact` reports its separate per-group
row cap in the `truncations` ledger independently of the record budget; the
budget divides what that cap leaves.

---

## Store coverage (`store_coverage`, issue #196)

The composite evidence answers — `eg query context` and `eg query task` —
carry a top-level `store_coverage` map on every successful answer:

```json
"store_coverage": {
  "code_graph": true,
  "agent_memory": false,
  "project": false,
  "artifact": false,
  "verification": false
}
```

Each boolean states whether the store contains at least one record in that
trust-section domain. It resolves the ambiguity of an empty section: an
empty `observations` array with `"agent_memory": false` means the
agent-memory domain was never ingested into this store (domain-absent);
the same empty array with `"agent_memory": true` means the domain is present
but this entity genuinely has no linked records there (entity-absent).

Shortest workflow that produces the signal:

```sh
eg scan ./my-repo --out graph.jsonl
eg query context my_symbol --graph graph.jsonl
```

A scan-only store reports `code_graph: true` and every other domain
`false` — that is the expected, honest shape of a structural-only store, not
a failure. Populate the other domains (`eg write observation`, `eg write
artifact`, `eg write verification`, `eg import-local-tasks`, …) and the
flags flip as each domain's first record lands.

Interpretation rules:

- `false` + empty section → "domain not present in this store". Never read it
  as "untested", "no failures", "safe", or "correct" — the signal is
  structural only. A store with no verification records cannot tell you
  anything about whether the code was tested; it tells you only that no
  verification records were ingested.
- `true` + empty section → "domain present, no records for this entity".
- The flags are tombstone-naive: they answer "was this domain ever ingested",
  not "does a live record exist right now". Forgetting every record of a
  domain does not flip its flag back to `false`.
- Error envelopes (`no_match`, `ambiguous_handle`, `unsupported_handle`)
  never carry `store_coverage` — the signal exists only on successful
  answers.
- Five consecutive queries over an unchanged store render byte-identical
  `store_coverage` within each lane. The CLI (`--graph` / `--data-dir`)
  serializes the map in the fixed declaration order (`code_graph`,
  `agent_memory`, `project`, `artifact`, `verification`); the MCP and daemon
  lanes serialize the same five values with alphabetical key order. The
  boolean values are identical across all lanes for the same store.

---

## Corpus scope (issue #427)

Every lane on this page discloses the corpus its answer was computed over via the
envelope fields `corpus_mode` / `corpus_mode_source` / `corpus_disclaimer`. The
full contract — the four `corpus_mode` values, the `--at-head`/`--all-history`
flag pair, and the per-category defaults — is documented once in
[Corpus scope for query lanes](corpus-modes.md).

- **`eg query file`** (issue #519) is **HEAD-anchored** by default over a
  `scan-history` store: it lists each symbol the file defines at HEAD **once**,
  at its latest version, and stamps `corpus_mode` / `corpus_mode_source` /
  `corpus_disclaimer` on each row. Before #519 it listed every commit version of
  each live symbol, so a symbol appeared once per commit. `--all-history`
  restores that every-version union listing (deleted symbols included);
  `--at-head` makes the default explicit. Both are mutually exclusive with each
  other and with `--at`/`--as-of` (exit 1 `unsupported_combination`). Over a
  plain current-tree scan the rows are unchanged and carry no corpus fields.
- **`eg query at`, `eg query locate`, `eg query who`** are
  **HEAD-anchored** by default (they disclose `head_anchored`, or
  `single_snapshot` over a snapshot-less store); an `--at`/`--as-of` selector
  pins a single commit (`commit_pinned`).
- **`eg query subsystem`, `eg query symbol`, `eg query context`** are now
  **HEAD-anchored** by default too (issue #456): over a `scan-history` store they
  read the records current at each repository's stamped HEAD (a record removed
  before HEAD no longer appears, and a live record is listed once, at its HEAD
  span, not once per commit it survived; issue #558), disclosing `head_anchored` / `default` (or
  `single_snapshot` over a snapshot-less store). Pass `--all-history` for the
  **union of all commit snapshots** (`union` / `explicit_flag`) — the pre-#456
  default — or `--at-head` to force the HEAD-anchored view explicitly. The two
  flags are mutually exclusive with each other and, on `eg query symbol`, with
  its `--at`/`--as-of` selector (a conflict exits `1` with
  `unsupported_combination`). `eg query symbol` discloses the corpus per row
  (it emits bare NDJSON rows); `subsystem`/`context` disclose it on the envelope.

## Deleted symbols stay searchable (`eg query symbol`)

Finding code that used to exist is one of the hardest questions to answer from
Git alone, so a current-state `eg query symbol <name>` never makes a deletion
unsearchable. A symbol the current code no longer has is returned as its OWN
row, after any live rows, marked `"status": "deleted"` and carrying a
`deletion` object that says how it left:

| `deletion.basis` | Meaning | Fields |
|---|---|---|
| `commit` | A recorded commit at or before the stamped HEAD removed it (the same change detection as `eg query lifeline`'s `removed` event). | `deleted_in_commit`, `deleted_at` (the commit's valid time) |
| `refresh` | `eg refresh` retired it: the working tree it scanned no longer has it (file deleted, symbol removed or renamed), and no recorded commit removes it. Whether that removal is committed is not recorded, and tombstones carry no clock, so neither is claimed. Once a refresh catches history up past the removing commit (ADR 0012), the row answers `commit` instead, exactly as a fresh `eg init` of the same history would. | `tombstone_record_id`, `scanned_head_commit` (the HEAD that tree sat on, when recorded) |
| `absent_at_head` | Not present at the stamped HEAD, and no commit that the store can place before it removed the symbol (for example, it only ever lived on another branch). | none |

When a `scan-history` window leaves the stamped HEAD out, "HEAD" here is the
newest indexed commit ([corpus modes](corpus-modes.md#a-window-that-leaves-head-out)).

Only the commits that lead to HEAD count (#838). A store can hold other lines
of history: a feature branch, or commits that a force push dropped. A removal
there is not the removal on this line, so the row names the commit of this line
or answers `absent_at_head`. The same answer comes back when the store cannot
connect a removal to HEAD: it lies before a gap between two replayed windows,
or HEAD itself is not in the recorded history (`eg refresh` reported `diverged`,
or ran with `--no-history`). `eg query lifeline` lists the removals on every recorded line.

The rest of the row is the symbol's LAST recorded version on the line of HEAD
(path, span, signature, `git_commit` of that version), so the old code can be
located. Code that only another line had shows its last version there.
A live row carries neither `status` nor `deletion`, so its shape is unchanged.
`--format text` prints `status: DELETED (<basis>)` and the deletion fields
under the row. Deleted rows go through the same `--repo`/`--package`/`--role`
scoping as live rows; a deleted symbol whose containment edges were retired
with it may resolve no owning repository, so an unscoped query is the reliable
way to find it.

The marker appears in the HEAD-anchored (default) and `single_snapshot`
corpora. `--all-history` already returns every historical version as an
ordinary row and adds none; `--at`/`--as-of` answer what existed at that point
and are unchanged. A name that never existed still exits `2`. Records evicted
with `eg forget-repo` are never surfaced. Other current-state lanes (`deps`,
`path`, `context`, …) treat a deleted symbol as absent.

---

## Trust class (`trust`, issue #114)

Every record a **cross-domain context answer** returns carries a single `trust`
field. A cross-domain answer deliberately puts code facts, agent observations,
project state, and verification evidence side by side — the one place where the
distinction between them can collapse. Without a per-row label the cheapest
thing a consuming agent can do is treat every row as equally true, which is the
failure the PRD calls out ("cannot distinguish source truth from agent guesses").

The lanes that carry the derived `trust` class described here:

| Surface | Notes |
|---|---|
| `eg query context` | all record sections + the `excluded` diagnostics |
| `eg query subsystem` | same, plus `semantic_drift` and `log_signatures` |
| `eg query locate` | the context sections **and** the located `symbol` / `enclosing_chain` rows |
| `eg query at` | the located `symbol` / `enclosing_chain` rows (shares the row shape; not itself a cross-domain answer) |
| `eg query semantic-context` | the context sections of each match **and** each match's own anchor row |
| `eg query task` | `tasks`, `acceptance_criteria` (incl. the nested `verification_record`), `source_facts`, `observations`, `artifacts`, `verification_evidence`, `reviews`, `external_links` |
| `eg query changes` | every record-shaped section: `changed_files`, `changed_symbols`, `commits`, `tombstones`, `drift_records`, `unexplained`, `observations`, `project_state`, `artifacts`, `verification_evidence` |
| `eg query error-context` | every `Row` and `SignatureBlock`, their nested `SourceHandle` / `BucketRow` projections, and the `excluded` diagnostics — alongside the pre-existing domain-lookup `trust_class` (see below) |
| daemon `observations_for_symbol`, `criteria_for_task` | the same sections as their CLI counterparts |
| MCP `symbol_context`, `task_evidence` | the same sections; MCP is the primary agentic consumption path |

The CLI, daemon, and MCP transports all call the same derivation over the same
kind of slice, so the *rule* cannot drift between them. One caveat: the CLI
lanes derive over their corpus-filtered slice (`--at-head` / `--all-history`,
see [Corpus scope](#corpus-scope-issue-427)) while the daemon's cross-domain
verbs have no corpus selector: `observations_for_symbol` answers from the
HEAD-anchored corpus, the CLI default (ADR 0020).

### Domain is not trust

Records already carry a `domain` namespace (issue #3), but `domain` is *where a
record lives*, not *how much it should be trusted*. An `agent_memory`
`Observation` may be an unverified guess, a guess backed by a passing
verification record, or one that has since been contradicted — all three sit in
the same domain. `trust` is what separates them.

### Vocabulary (closed)

| `trust` | Meaning | Typical kinds |
|---|---|---|
| `source_derived` | Deterministic code-graph or semantic-derived fact | `Symbol`, `File`, `Module`, `Import`, `Commit`, `Change`, `Diagnostic`, `ScanCoverage`, `PanicRiskSite`, `DebtMarker`, `UnsafeSite`, `DependencyDeclaration`, `Repository`, `SemanticDrift`, `EmbeddingModel`, `EmbeddingVector`, and code-graph topology edges |
| `verification_evidence` | A recorded verification execution | `Verification`, `CommandEvidence`, `CommandRun`, `TestRun`, `CIStatus`, `BenchmarkRun`, `CoverageReport`, `ProofResult` |
| `agent_verified` | Agent-authored claim citing at least one live **passing** verification record | `Observation`, `Decision`, `Failure` |
| `agent_unverified` | Agent-authored claim with no such citation | `Observation`, `Decision`, `Failure` |
| `agent_contradicted` | Agent-authored claim displaced by a live `CONTRADICTS`/`SUPERSEDES` relationship | `Observation`, `Decision`, `Failure` |
| `project_state` | Imported external work state | `Task`, `AcceptanceCriterion`, `LocalTask`, `GitHubIssue`, `PR`, `Review`, `ExternalIdentity`, `ReviewStateTransition`, `ExternalLink`, `Product`, `Project`, `Plan` |
| `artifact` | Produced bytes | `Artifact`, `PatchArtifact`, `FileEdit` |
| `runtime_observation` | A program's own claim about its execution | `LogSource`, `ErrorSignature`, `LogEvent`, `LogOccurrenceBucket` |
| `other` | No derivation rule applies | `Agent`, `AgentSession`, `AgentRun`, `AgentTurn`, `ToolCall`, `CostUsage`, `Retraction`, user-context kinds, non-topology edges |

The vocabulary is closed and the classifier is an exhaustive match over every
node kind with **no wildcard arm**, so a newly added kind fails to compile until
it is deliberately classified. A kind with no rule maps to `other` — never to
`source_derived` or `verification_evidence`.

### Derivation rules

`trust` is a deterministic function of the record's node kind plus its evidence
and contradiction edges **at the queried snapshot**. Re-running the same answer
over an unchanged store yields byte-identical labels; no wall clock, ranking, or
numeric confidence is involved (per-observation `confidence` is a separate
field and is unaffected).

Non-agent kinds are labelled from their kind alone. Agent-authored kinds
(`Observation`, `Decision`, `Failure`) are resolved in this precedence order:

1. **Displaced → `agent_contradicted`.** The claim is superseded or contradicted
   at this snapshot. Resolved by the same resolver that drives the
   `temporal_status` field and the `excluded` section, so `trust` can never
   disagree with them. A supersession *cycle* counts as displaced for the same
   reason `--supersession exclude` drops it: the chain is broken, so the claim
   cannot be presented as current.

   Issue #114 folds `SUPERSEDES` and `CONTRADICTS` into this single label. Read
   it as **displaced** — "another record has taken this one's place, do not act
   on it" — rather than as a claim that the two records assert opposite things.

2. **`agent_verified`.** The claim cites at least one live verification-domain
   record through a backing relation (`VALIDATED_BY`, `HAS_EVIDENCE`, or
   `PRODUCED_EVIDENCE` — as an evidence link on the claim or an outgoing edge
   from it) **and** that record's recorded outcome is passing. A passing outcome
   is a `status` of `pass`, `passed`, or `success` (trimmed, case-insensitive);
   when `status` is absent, an `exit_code` of `0` counts. Anything else —
   including an absent or unrecognized status — is **not** passing, so the
   derivation fails closed to `agent_unverified` rather than overclaiming.

   Contradiction wins over verification: a displaced claim that also cites a
   passing run is `agent_contradicted`, not `agent_verified`.

3. Otherwise **`agent_unverified`.**

A tombstoned verification record is treated as absent and confers nothing. A
generic relation that merely happens to point at a verification record (e.g.
`RELATES_TO`) does not verify a claim.

The backing-relation traversal is the one `--verified-only` uses on
`eg query memory` and `eg query semantic-memory`, so the two surfaces agree on
*which* records back a claim; `agent_verified` adds the passing requirement on
top.

### What a `trust` label does not claim

- `verification_evidence` marks a **recorded verification execution**, never
  proof of correctness or that the check passed. Read the row's own `status`.
- `agent_verified` states that the claim **cites** a live passing verification
  record. It is a structural fact about the graph, not a truth judgement about
  the claim.
- `source_derived` states that the record was derived deterministically from
  source — not that it still matches the working tree. Use `--repo-path` for
  that ([store freshness](#store-freshness---repo-path-issue-82)).
- `project_state` is a claim made by an issue tracker, not verified by Egregore.
- `agent_contradicted` marks the claim as displaced. It is not a verdict that
  the displacing record is correct.

### A different `trust` key on the single-domain lanes

Several **single-domain** lanes already emit a top-level `trust` field with a
*different* vocabulary, and they are unchanged:

| Lane | `trust` value | What it means there |
|---|---|---|
| `who-imports`, `who-constructs`, `debt-markers`, `unsafe-sites`, `unwrap-expect` | `source_fact` | every row is an extractor fact — a fixed row-class label, not a derived class |
| `change-impact` | `impact_lead` | the row is a lead to inspect, not a fact |
| `deps`, `transitive-callees` | `dependency_lead` | ” |
| `path`, `transitive-callers` | `reachability_lead` | ” |
| `tests` | `reachability_lead` | the row is a test symbol with a `CALLS` path to the target — a lead to run, not proof the test covers it |
| `coupling` | `historical_co_change_lead` | ” |
| `task-ready` | `eligibility_lead` | the row is a dispatch-eligibility lead — every declared dependency is `closed_completed` — not a safety or correctness claim |
| `task-overlap` | `inspection_lead` | the row is a footprint-overlap inspection lead — two in-flight tasks name the same code-graph handle(s) — never proof of edit conflict, correctness, or verification |
| `task-evidence-gate` | `evidence_gate` | the row is a completion-gating lead — every acceptance criterion has a live passing verification record — not a claim the task is correct, safe, or complete |
| `task-list` | `status_lead` | the row is an imported-intent status lead — the source system says this work is in this status — never proof the code changed, the criteria hold, or any verification passed |

Those lanes return rows from **one** domain, so there is nothing to
disambiguate: their `trust` names the kind of answer the whole lane gives. The
derived vocabulary on this page applies **only** to the cross-domain answers
listed above, which is where the distinction actually has to be made per row.

The practical consequence: `trust` is only comparable across lanes of the same
family. A consumer that wants the derived class must read it from a
cross-domain answer; treating `who-imports`'s `source_fact` and `context`'s
`source_derived` as the same string will not work. This overlap is a known
wart — unifying it would be a breaking change to the documented output of ten
shipped lanes and is deliberately out of scope here.

### Relationship to the older `trust_class` field

Some lanes (`eg query memory`, `eg query sessions`, `eg query
symbol --tx-as-of`, `eg query error-context`, and the subsystem `log_signatures`
rows) already emit a `trust_class` field. That one is a **static, kind-only** bucket and is
unchanged. `trust` is the **derived** per-row class described above; where the
two overlap they agree, modulo two deliberate refinements:

| `trust_class` | `trust` |
|---|---|
| `source_fact` | `source_derived` |
| `agent_authored` | `agent_verified` / `agent_unverified` / `agent_contradicted` |
| all others | identical string |

`eg query error-context` emits both. Its `trust_class` is a pure **domain**
lookup — every agent-memory record reads `agent_observation` whatever its
evidence — so a verified and a contradicted observation are indistinguishable
there. Read `trust` when that distinction matters.

### Rows that carry no `trust`

The `unresolved` section describes an evidence link whose target record is
**absent** from the store slice. There is no record to classify, so those
entries carry no `trust` — labelling an absence would be fabrication. The
`excluded` diagnostics section does carry `trust`, since those entries name real
records the answer chose to withhold.

---

## Store freshness (`--repo-path`, issue #82)

`eg query symbol`, `eg query file`, and `eg query context` accept an optional
`--repo-path <DIR>` pointing at a working tree. When set, each result carries a
non-fatal `freshness` field with a stable code (`fresh` / `stale_head` /
`stale_dirty` / `unknown`) computed by comparing the store's stamped
[source snapshot](../schema/source-snapshot.md) against that working tree, so an
agent can downgrade trust in a cited `repo_relative_path` + `span` handle. The
result is **never suppressed** on a non-`fresh` verdict.

Without `--repo-path` the `freshness` field is absent and output is unchanged.
See [`freshness.md`](freshness.md) for the standalone store-level report.

---

## Extraction completeness (`extraction_completeness`, issue #87)

`eg query symbol` and `eg query file` return an `extraction_completeness` signal (`complete` / `partial`) in their JSON output format.
- `complete`: The queried file or symbol scope contains zero `Diagnostic` markers (unparsed macro blocks or syntax errors).
  A file whose syntax tree holds an error has one `syntax_error` marker (issue #777), for example a file with merge-conflict markers; see [diagnostics.md](diagnostics.md).
- `partial`: The scope contains at least one active `Diagnostic` marker, indicating that code extraction may have been incomplete, and some symbols or elements within this scope might be missing from the index.

For `eg query file <file>`, if the completeness is `partial`, the output also includes a `diagnostics` array enumerating the active diagnostic markers within that file (each containing `record_id`, `repo_relative_path`, and `span`). The array is on the first printed row.

A path can exist in several repositories of one store. Each row reads only the markers of its own repository (issue #783): without `--repo`, the rows of one repository can be `complete` while the rows of another are `partial`, and each repository's `diagnostics` array is on the first printed row of that repository. A marker whose repository cannot be proven counts for every row at its path, because a hidden gap is worse than a cautious answer.

The completeness signal is advisory and states only that extraction *may* be incomplete in the scope; it does not make direct truth claims about symbol presence or absence.


---

## Cross-Producer Determinism & Portable Spans

Egregore guarantees cross-platform and cross-producer byte-for-byte stable scans for identical Git commits:

1. **Path Normalization**: All `repo_relative_path` and path-based fields are normalized to use forward slashes (`/`) as separators, ensuring that scans run on Windows do not leak backslashes (`\`) compared to scans on POSIX systems.
2. **Line-Ending Normalization (Portable Spans)**: Source files are normalized to use LF (`\n`) line endings before syntax parsing and span generation. As a result, all `SourceSpan` byte offsets (`start_byte`, `end_byte`) are completely portable and stable regardless of whether the local checkout has LF or CRLF (`\r\n`) line endings (e.g. from Git's `core.autocrlf` setting).
3. **Identity Stability**: Node and edge stable record IDs are computed on normalized inputs and match perfectly across platforms.

### Distinctions from other axes

- **VS. Freshness/Staleness (issue #82)**: Line-ending normalization ensures that identical content produces identical facts. Working-tree staleness (dirty files or HEAD changes) is an orthogonal axis tracked by the `freshness` signals.
- **VS. Extraction Accuracy (issue #93)**: Portable spans guarantee structural identity and portability of spans across platforms; they do not impact the linguistic precision or syntax coverage of the language-specific extractors.

---

## Result ordering contract (issue #199)

The sections above pin determinism on the **write** side. This section pins it
on the **read** side: the same query against an unchanged store returns rows in
a stable, reproducible order on every run, on every machine, so answers can be
cached, asserted on in regression tests, and reproduced elsewhere without the
ranking quietly reshuffling.

**The guarantee.** Every query lane emits its rows in a documented canonical
total order, and the order is decided **before** any `--limit` truncation — so
both the row sequence and the set of rows kept at the truncation boundary are
stable:

| Lane | Canonical order (total — no two distinct rows ever swap) |
|---|---|
| `eg query semantic`, `semantic-memory`, `semantic-context` (embedded and `--daemon`) | score **descending**, then `record_id` **ascending** |
| `eg query symbol` (pattern) | `repo_relative_path`, then span start line, then `record_id` |
| `eg query symbol --at` | `record_id` |
| `eg query file` | span start line, then `record_id` |
| `eg query drift` | drift score **descending**, then `record_id` |

**The tiebreaker is observable.** When two or more rows share an identical
score, the secondary key (`record_id`, a stable content-derived ID printed on
every row) decides their order — you can see the tiebreak in the output, and
re-running the query reproduces it exactly. Float scores compare with
`total_cmp`, so even NaN takes a deterministic position instead of collapsing
to "equal".

**What is (and is not) promised.**

- Re-running the identical invocation against an **unchanged store** yields
  byte-identical ordered `record_id` lists — 20/20 on the fixture corpus.
  This covers the semantic path too: the vector index is approximate (HNSW),
  and equal-score hits arrive in an unstable raw order, so the canonical
  sort is applied to the full candidate pool *before* the top-N cut.
- The contract governs **order stability, not ranking quality**: whether the
  ranking is *good* is calibrated separately (issues #58/#106). A model
  change is expected to change scores (issues #167/#104).
- The contract assumes an **unchanged store snapshot** (concurrent-writer
  visibility is owned by #197) and covers whatever subset `--limit` /
  `--max-records` returns — the subset itself is stably ordered.
- **Across independently built stores** (same JSONL ingested twice, or two
  OS targets): identical score multisets produce identical orders. The
  approximate vector index may, in rare cases, return a marginally different
  candidate *set* at the truncation boundary across independent builds;
  that residual ANN divergence is explicitly out of contract.

---

## Owning-package scope (`--package`, issue #117)

Every code fact carries `crate_attribution` — the owning Cargo package's name
plus the repo-relative path of the owning `Cargo.toml`, resolved from the
nearest enclosing manifest — so `eg query symbol` and `eg query symbols` rows
name their crate, and two same-named symbols in different member crates are
distinguishable without reading a manifest.

```powershell
eg query symbol handle --graph graph.jsonl --package alpha
eg query symbols "*" --graph graph.jsonl --package alpha
```

- Matching is **exact**: no case folding, no `-`/`_` normalization.
- An unknown selector exits **1** with
  `{"code":"unknown_package_selector","known_packages":[…]}`; a known package
  with zero matching rows exits **2**. A typo is never a silent empty answer.
- A package name owned by two or more repositories in a shared store exits **1**
  with `ambiguous_package_selector`; add `--repo` to disambiguate. `--package`
  and `--repo` compose as an intersection.
- `--package` with `--daemon` exits **1** (`unsupported_combination`): the
  daemon's symbol projection carries no attribution, so the flag is refused
  rather than silently ignored.
- Spelled `--package`, **not** `--crate` — `eg query who-imports --crate` means
  something unrelated (module-path unification).

An **absent** `crate_attribution` key means attribution is unknown — the record
either predates issue #117 or was minted by a producer other than `eg scan` /
`eg refresh` / `eg scan-history`. That is a different fact from a present value
carrying `status: "unattributed"` (computed, and provably no owner). In
`--format text` an absent field prints nothing.

Attribution is nearest-enclosing-manifest **directory containment**, never proof
the file is compiled into that package. Full contract, including the closed
unattributed-reason set and every documented limit, in
[`crate-attribution.md`](crate-attribution.md).

## Test-vs-production role (`--role`, issue #238)

Every Rust `Symbol` and `File` record carries a deterministic `role` —
`"test"` or `"production"` — derived from source signals only:

- a `#[test]`-family attribute (`#[test]`, `#[tokio::test]`, `#[bench]`, …),
- lexical membership under a `#[cfg(test)]` module (inline or out-of-line),
- a file rooted under `tests/` or `benches/`.

Anything else is production. The role is **additive metadata, never an identity
input**: it does not contribute to stable record IDs.

`eg query symbol` and `eg query file` accept `--role all|production|test`
(default `all`) and expose `role` on every row in JSON and text. `--role all`
returns every row, including records from graphs that predate issue #238 whose
role is unknown; `--role production` / `--role test` keep only rows carrying
that explicit role. An absent `role` key means the record predates issue #238
— unknown, never fabricated as `"production"`. In `--format text` an absent
field prints nothing.

A scoped query that matches nothing exits **2** (`no match found`); the filter
is order-preserving, so a scoped answer is always a subsequence of the
unscoped one. On `--daemon` the filter applies client-side, to the `role` that
the daemon returns on each row. Full contract,
including the closed signal set and the out-of-line propagation rule, in
[`test-production-roles.md`](test-production-roles.md).

## Conditional-compilation gates (`cfg`, issue #190)

Every Rust `Symbol`, `Module`, and `File` record carries a deterministic `cfg`
gate chain — the normalized `#[cfg(...)]` / `#[cfg_attr(...)]` predicates
lexically gating the item — derived from source signals only. Each entry is the
predicate **exactly as written** (interior whitespace collapsed), e.g.
`"feature = \"embedded-aletheiadb\""`; predicates are recorded, never
evaluated, satisfied, or expanded.

Composition rule — outermost gate first:
1. the file's `#![cfg(...)]` / `#![cfg_attr(...)]` inner attributes,
2. every enclosing gated item or module, outermost first (an inline module's
   own `#![cfg(...)]` body attributes gate the module, so they travel with
   its outer attributes),
3. the item's own `#[cfg(...)]` / `#[cfg_attr(...)]` attributes, in source order.

The item's effective compilation gate is the conjunction of the `#[cfg(...)]`
entries. A `#[cfg_attr(predicate, …)]` entry records the predicate gating that
attribute's application — not the item's compilation — so
conditional-compilation facts are never silently dropped.

Out-of-line modules: a `#[cfg(...)] mod x;` declaration's full chain is
prepended to every `File` / `Symbol` / `Module` record of the target file by a
repo-wide pass (transitive — gates accumulate through chains of gated
declarations). If any declaration loading the file is ungated, the file
inherits no gates: it compiles without them. When several gated declarations
load one file, the target inherits the union of their chains.

The chain is **additive metadata, never an identity input**: it does not
contribute to stable record IDs. An absent `cfg` key means the record predates
issue #190 or the item is ungated — unknown-or-absent, never a fabricated
gate. In `--format text` an absent field prints nothing; a present chain
renders as `cfg: <gate> && <gate>` (the JSON array is authoritative).

`eg query symbol` and `eg query file` expose `cfg` on every row in JSON and
text, including the `--at` / `--as-of` temporal lanes and daemon records.
Only the AST is read: comments, string literals, and doc text never mint
gates. Out of scope: evaluating feature sets or target semantics, Cargo
feature graphs, temporal cfg diffs, and cfg linting.

## Repository scope (`--repo`, issue #67)

A shared local store can hold more than one repository, and two repositories
routinely contain the same repo-relative path (`src/lib.rs`) or the same
symbol name (`Widget`). `name` and `repo_relative_path` alone are therefore
not unique handles: a citation that names the right-looking path in the wrong
repository is worse than a clean no-match. Repository scope keeps the
repository boundary explicit on every public code query.

### Shortest local workflow

```sh
# Two local repositories scanned into one store — no network, no git remote
# required (operator overrides force distinct identities for plain dirs):
eg scan ./widget-a --repo-id-override widget-a --out a.jsonl
eg scan ./widget-b --repo-id-override widget-b --out b.jsonl
cat a.jsonl b.jsonl > store.jsonl

# Scope a query to exactly one repository:
eg query symbol widget --graph store.jsonl --repo widget-a
eg query file src/lib.rs --graph store.jsonl --repo widget-a
```

The same `--repo` flag works against an embedded store (`--data-dir`) and
through the daemon (`--daemon`), where it maps to the `repo` query-verb param
(see [`docs/schema/daemon-query.md` §5.1](../schema/daemon-query.md)).

### Selector forms

`--repo` accepts the stable `Repository` record ID or any human-usable handle
from the repository identity payload
([`docs/schema/repository-identity.md`](../schema/repository-identity.md)):

| Selector | Example |
|----------|---------|
| Stable repository record ID | `codegraph:v4:e2aa0c…` |
| Display name (remote-derived `owner/name`) | `acme/widget` |
| Short name (final path segment of the display name) | `widget` |
| Basename / operator override | `widget-a` |
| Normalized remote URL | `https://github.com/acme/widget` |
| Root commit SHA (`local_root_commit` identities) | `83fa99…` |
| Canonical path (`local_path` identities) | `/home/me/src/widget` |

Tombstoned `Repository` records (e.g. after an identity change in an
incremental scan) are not selectable and never make a live repository's
selector ambiguous.

Failures are stable, machine-readable JSON on stderr with exit code `1`:

- `{"code":"unknown_repository_selector","selector":"…"}` — nothing matches.
- `{"code":"ambiguous_repository_selector","selector":"…","candidates":[…]}` —
  more than one repository matches (e.g. two repos sharing a basename). The
  candidates list every matching repository record ID; Egregore never picks
  one implicitly.

### When repository scope is required

- **Unscoped list queries** (`eg query symbol`, `eg query file`, `eg query
  drift`, `eg query semantic`) stay usable in a multi-repo store: every row
  carries `repository_id` and `repository`, and colliding rows from different
  repositories are returned side by side — never merged across the boundary.
  `eg query orient` gives each repository its own module tree
  ([`orient.md`](orient.md)).
- **Unscoped single-answer time views** (`eg query symbol --as-of`, `--at`)
  fail closed on a collision with
  `{"code":"ambiguous_repository","repositories":[…]}` and exit `1`, because a
  single row cannot represent two repositories. Re-run with `--repo`. (Two
  distinct same-named symbols inside one repository are `ambiguous_symbol`,
  resolved with `--candidate`; see the `eg query symbol` section.) Rows the
  store topology cannot attribute (legacy records) count as their own
  candidate group; when one contributes to the collision the diagnostic adds
  `"includes_unattributed_rows":true`.
- **Scoped `eg query file`** excludes a matching path in another repository
  from the result set and reports it only through a stderr diagnostic:
  `{"code":"excluded_other_repositories","repo_relative_path":"src/lib.rs",
  "excluded_repository_count":1,"excluded_row_count":2}`.

Repository scope composes with the temporal selectors: `--repo` answers
"which repository?", `--at`/`--as-of`/`--tx-as-of` answer "which time view?"
([`docs/schema/temporal-selectors.md`](../schema/temporal-selectors.md));
neither dimension silently widens the other.

### Compared to the boring alternatives

| Tool | How it scopes | What it lacks here |
|------|---------------|--------------------|
| `rg` / `git grep` / `git log -S` from one checkout | Implicitly: you run it inside a single working tree | No shared store, no temporal graph, no drift/semantic/evidence joins; scoping disappears the moment results from several checkouts are merged into one report |
| GitHub Code Search `repo:owner/name` ([syntax](https://docs.github.com/en/search-github/github-code-search/understanding-github-code-search-syntax)) | Explicit `repo:` qualifier | Hosted-only; no local store, no AletheiaDB trust separation, no valid/transaction-time views |
| Sourcegraph `repo:^github\.com/acme/widget$` ([docs](https://sourcegraph.com/docs/code-search/queries)) | Explicit `repo:` filter with revision scoping | Server deployment; not a local-first evidence-citable graph that joins to agent memory and verification records |
| rust-analyzer / SCIP workspace navigation | Project-root-relative documents inside one workspace | Single-workspace by construction; cannot answer for a shared store where two repositories carry the same project-root-relative path |

Egregore's slice is narrower than any of these on raw search, and that is the
point: a repository-scoped, locally citable row (`record_id` +
`repository_id` + path + span) that later joins to memory, task, artifact, and
verification domains without leaving the shared store.

---

## eg query subsystem

Return every known cross-domain fact for a repository-relative directory / module
prefix in one trust-separated envelope (issue #83): code facts, agent
observations, project state, artifacts, verification evidence, semantic drift,
runtime error signatures, and unresolved evidence links.

```text
eg query subsystem <PREFIX> --graph <PATH> [--format json|text] [--agent <AGENT_ID>] [--not-agent <AGENT_ID>]
eg query subsystem <PREFIX> --data-dir <DIR> [--format json|text] [--agent <AGENT_ID>] [--not-agent <AGENT_ID>]
```

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `<PREFIX>` | yes | Repository-relative directory / module prefix, e.g. `src/adapters`. |
| `--graph <PATH>` | one of `--graph` / `--data-dir` | Graph JSONL produced by `eg scan`, `eg scan-history`, `eg scan-logs`, and/or `eg resolve-frames`, concatenated. |
| `--data-dir <DIR>` | one of `--graph` / `--data-dir` | Embedded store directory (transaction-time-current view). |
| `--format` | no | `json` (default) or `text`. |
| `--agent <AGENT_ID>` | no | Restrict the `observations` section to memories authored by this agent identity (see "Author scoping"). |
| `--not-agent <AGENT_ID>` | no | Exclude observations authored by this agent identity (see "Author scoping"). |

### Prefix matching

Matching is **segment-aware**: `src/alpha` matches `src/alpha` and
`src/alpha/foo.rs` but never `src/alphabet/x.rs`. Both `src/alpha` and
`src/alpha/` normalize identically.

### Exit codes

| Code | Meaning |
|------|---------|
| `0` | At least one record resolved under the prefix. |
| `1` | `malformed_prefix` — the prefix is empty or reduces to nothing after stripping trailing slashes. |
| `2` | `no_match` — no records found under the prefix. |

### Envelope sections

The JSON envelope carries `ok`, `prefix`, and the trust-separated sections
`source_facts`, `topology_edges`, `observations`, `project_state`, `artifacts`,
`verification_evidence`, `semantic_drift`, `log_signatures`, `unresolved`, and
`excluded`. `log_signatures` and `unresolved` are **always present** (`[]` when
empty); `topology_edges` and `excluded` are omitted when empty.

### Policy (issue #169)

Policy is **not folded** into this lane. The #169 policy fold is anchored to a
single symbol/file identity (scope auto-derived from the anchor's own facts);
a subsystem answer aggregates a whole subtree, so there is no single anchor to
attribute policy to. To see the policy governing a specific symbol under the
prefix, call `eg query context <NAME>` instead. See
[`docs/cli/policy-context.md`](policy-context.md) for the lane matrix.

### Author scoping (issue #195)

`--agent <AGENT_ID>` restricts the `observations` section to memories authored
by that agent; `--not-agent <AGENT_ID>` excludes that agent's memories. Both
may be given (an observation must satisfy both; when both name the same agent
the exclusion wins). With no selector the answer is unscoped (default behavior
unchanged).

- Each observation row already carries its author as first-class fields
  **`agent_id`** and **`session_id`** — never buried inside raw provenance.
- The selector applies to the agent-authored `observations` section only.
  Deterministic code-graph facts (the `source_facts` section) carry no
  `agent_id` and are never presented as author-scoped memory.
- Matching is exact, case-sensitive equality on the `agent_id` handle.
- When the selector is active the envelope carries an `author_scope` section
  documenting the applied filter, so an empty `observations` array is an
  explicit empty result — not an error and not a silent fallback to unscoped
  recall:

```json
{
  "author_scope": {
    "agent": "agent_9",
    "author_field": "agent_id",
    "observations_matched": 0,
    "observations_total": 3
  }
}
```

`author_field` names the observation field carrying the author; `agent` /
`not_agent` echo the selectors spelled on the command line
(`--agent` / `--not-agent`); `observations_matched` / `observations_total`
count the section after / before the filter.

### `log_signatures` (issue #325)

Runtime `ErrorSignature` records (from `eg scan-logs` #320, resolved to code by
`eg resolve-frames` #322) whose backtrace frames land under the prefix.

**Scope rule (frozen).** A signature appears iff at least one of its
`FRAME_RESOLVES_TO` edges carries a `resolved` **or** `path_only` resolution
whose code-graph target's `repo_relative_path` passes the same segment-aware
prefix matcher used everywhere else in this lane. A signature whose only
in-prefix frames are `ambiguous` or `unresolved` never enters `log_signatures`;
its dangling frame targets surface through the `unresolved` section instead, so
they are never silently dropped. Sibling paths never bleed: a signature
resolving into `src/alphabet` never appears for `src/alpha`.

Rows are coalesced by stable signature ID (a graph combining multiple
`scan-logs` outputs carries the same signature ID once per source): earliest
`first_seen`, latest `last_seen`, summed `occurrence_count`. Rows sort by
`record_id` and output is byte-identical across runs.

| Field | Type | Always present | Description |
|-------|------|----------------|-------------|
| `record_id` | string | yes | Stable `ErrorSignature` record ID (`log:v2:…`). |
| `kind` | string | yes | Always `"ErrorSignature"`. |
| `trust_class` | string | yes | Always `"runtime_observation"`. |
| `schema_version` | number | yes | Log-domain schema version. |
| `severity` | string | yes | Closed severity class: `fatal` / `error` / `warn`. |
| `occurrence_count` | number | yes | Total occurrences summed across scanned sources. |
| `template_excerpt` | string | yes | Bounded, post-redaction template excerpt — the only permitted message text; never raw log text. |
| `first_seen_valid_time` | string | when recorded | Valid time of the earliest occurrence. |
| `last_seen_valid_time` | string | when recorded | Valid time of the latest occurrence. |
| `resolved_frames` | array | yes | In-prefix resolved frames, each with `frame_index`, `frame_resolution` (`resolved` / `path_only`), `target_repo_relative_path`, and (for a `Symbol` target) `target_span`. |

**Rows are leads, not proof.** A signature is a producing program's own claim,
deterministically parsed but never verified; a frame binding proves the frame
*names* the symbol, never that the symbol is at fault. An empty `log_signatures`
means "no scanned source resolved here", **not** "no errors exist".

`occurrence_count` reflects the **scanned log sources only**, not all runtime
reality: counts sum across the sources you scanned, and re-scanning the same log
inflates them (issue #361). Over `--graph` (concatenated JSONL) duplicate-ID
signatures from distinct sources are coalesced here; over `--data-dir` the
embedded store already retains one record per stable log ID (last-write-wins),
so cross-scan coalescing is not reconstructable there — combine `scan-logs`
outputs at the `--graph` level or use per-source stores for multi-scan
aggregation (issue #363).

**When to use vs `eg query error-context` (#324).** Use `subsystem` for
directory-first triage ("what's happening under `src/adapters`?"); use
`error-context` (when available) for error-first triage ("what does this
signature touch?"). This lane is the health report; `error-context` is the
error's neighborhood.

---

## eg query context

Evidence-backed context for a **symbol** (issue #38), trust-separated into
`source_facts`, `topology_edges`, `observations`, `project_state`, `artifacts`,
`verification_evidence`, `drift_history`, and `unresolved` (see
[The context bundle](#the-context-bundle)).

### Policy section (issue #169)

Every symbol context also folds active approved user-context policy into a
`policy` section: the durable `Preference` / `WorkflowRule` /
`NamingDecision` / `Constraint` records whose scope applies to the symbol's
own facts (owning repository, repo-relative path, language) — no
caller-supplied filter. Each row cites its approval-decision handle and
activation time; pending, rejected, deferred, superseded, and revoked
records never surface. Always present, possibly empty. See
[`docs/cli/policy-context.md`](policy-context.md) for the scope semantics,
lane matrix, and the offline approve-then-ask workflow.

```text
eg query context <NAME> --graph <PATH> [--repo-path <DIR>] [--max-records N] [--candidate <RECORD_ID|FILE:SPAN>] [--max-tokens N | --max-bytes N]
```

### Budgeted context packs (issue #131)

Pass `--max-tokens N` or `--max-bytes N` to fit the context bundle into a
caller-supplied size ceiling instead of printing the full answer. The pack is
assembled from the same resolved context, trust index, supersession, corpus,
freshness, and section builders as the un-budgeted answer — only the
rendering changes.

- `--max-tokens N` counts with the pinned deterministic `word-punct-v1`
  method (issue #84); `--max-bytes N` counts the rendered JSON's UTF-8
  bytes. The two are mutually exclusive — pick one ceiling.
- Both are mutually exclusive with `--max-records`: a pack's sections are
  bare arrays (see below), so the #211 truncated-section accounting cannot
  render inside one, and exclusivity avoids a new silent-omission class.
- The pack prints as **compact** JSON: the budget counts rendered bytes, so
  the printed text is exactly what was measured — stdout carries no
  trailing newline, so `budget.measured` in byte mode equals the stdout
  byte length.

The envelope keeps the un-budgeted answer's shape — `ok`, `symbol_name`,
`freshness`, the ten sections as bare arrays (an empty `topology_edges`
section is omitted, exactly as the un-budgeted answer omits it),
`excluded`, `corpus_mode`/`corpus_mode_source`/`corpus_disclaimer`,
`store_coverage` — plus a `budget` accounting block:

| Field | Type | Description |
|-------|------|-------------|
| `budget.mode` | string | `"tokens"` or `"bytes"`. |
| `budget.budget` | number | The caller-supplied ceiling. |
| `budget.measured` | number | Measured size of the printed pack in the budget's units. Never exceeds `budget`. |
| `budget.result_complete` | boolean | `true` when nothing was shed. |
| `budget.token_count_method` | string | `"word-punct-v1"` in token mode; absent in byte mode. |
| `budget.drop_account` | object | Present only when `result_complete` is `false`. |

The drop account is explicit, never silent:

| Field | Type | Description |
|-------|------|-------------|
| `drop_account.dropped_count` | number | How many ROWS the budget shed (not unique IDs — see below). |
| `drop_account.dropped_record_ids` | string[] | The shed rows' stable IDs, lowest-priority first (worst-first shed order). |

**Drop-account identity.** `dropped_count` counts shed rows. Each entry in
`dropped_record_ids` is the shed row's stable ID. For unresolved rows the ID
is the `source_record_id`: this may duplicate the ID of a kept source-fact
row, because the unresolved entry is a separate row (a dangling reference)
from the source fact itself. The duplication is honest — the source fact was
kept, the unresolved reference was shed.

**AC8 projection.** The pack projects rows for citability, not raw payloads.
The raw `text` field (transcript/command-output/patch body) is stripped from
observation rows in the pack. The summary, provenance handles, and evidence
links remain — they are the citable handles. This projection applies to the
budgeted pack only; the un-budgeted `query context` output is unchanged. A
complete pack (nothing shed) is therefore identical to the un-budgeted
answer's sections except for the AC8 `text` redaction.

**Fill priority (deterministic).** Records shed worst-first; a record is
never split — rows are kept or dropped whole, in their original section
order. The assembler evaluates every nonempty prefix in priority order and
keeps the largest one that fits. Pack size is not monotonic in the prefix
length (shedding a row removes its bytes but adds its ID to the drop
account), so greedy shedding could miss a fitting pack; exhaustive prefix
evaluation cannot. Priority is a total order:

1. Trust class, highest first: `source_derived`, `verification_evidence`,
   `agent_verified`, `project_state`, `artifact`, `runtime_observation`,
   `agent_unverified`, `agent_contradicted`, `other` (the stable wire
   strings from the `trust` field). Deterministic code
   facts always outrank every agent-authored class, so budget pressure can
   never promote a guess into source truth.
2. Within one trust class, section relevance: source facts, topology edges,
   verification evidence, decisions, project state, artifacts, drift
   history, unresolved references, policy, and agent observations last.
3. Ties break on record ID, then original row position.

**Complete pack.** When everything fits, `result_complete` is `true`, there
is no `drop_account`, and every section is identical to the un-budgeted
answer's — the pack is the same answer plus the `budget` block.

**Too-small budget.** A budget that cannot hold even one whole record —
measured against the fixed envelope plus the single highest-priority
record — fails instead of returning a half-record. The command prints a
stable machine-readable envelope to stdout and exits `3`:

```json
{"ok":false,"error":{"code":"budget_too_small","symbol_name":"Widget",
 "budget_mode":"tokens","budget":1,"first_record_cost":183,
 "message":"budget of 1 tokens cannot hold even one whole record; the smallest possible pack costs 183 tokens"}}
```

`first_record_cost` is the minimum budget that could succeed. The envelope
is deterministic: identical inputs produce identical bytes.

Budgeted queries are read-only — the graph file is never modified — and
deterministic: five runs of the same query produce byte-identical output.

### Ambiguous names (issue #192)

A name shared by two or more **distinct** symbols (e.g. `Foo::new` and
`Bar::new`) is never merged into one blended answer — that would attribute one
symbol's history, decisions, and evidence to another. Instead the command
prints a disambiguation envelope to stdout and exits `1`:

```json
{"ok":false,"error":{"code":"ambiguous_symbol","symbol_name":"new",
 "message":"the name matches more than one distinct symbol; re-run with --candidate <record_id|file:span handle>",
 "candidates":[
   {"record_id":"codegraph:v4:...","symbol_name":"new",
    "repo_relative_path":"src/bar.rs","span":{...},
    "file_span_handle":"src/bar.rs:30-35"},
   {"record_id":"codegraph:v4:...","symbol_name":"new",
    "repo_relative_path":"src/foo.rs","span":{...},
    "file_span_handle":"src/foo.rs:10-15"}]}}
```

One entry per distinct symbol identity (distinct stable record IDs, ADR 0004),
deterministically ordered by repo-relative path, then span start line, then
record ID. Tombstoned symbols and historical (temporal) snapshots follow the
usual current-state vs history rules — only the identities a plain recall
would have merged count toward ambiguity.

Re-run with `--candidate` holding one candidate's `record_id` or
`file:span` handle (`path:start_line-end_line`) for context scoped to exactly
that symbol — zero records belonging to a sibling symbol appear in any
section. An unresolvable `--candidate` is a `no_match` (exit `2`), never a
guess.

### Exit codes

| Code | Meaning |
|------|---------|
| `0` | Context printed (single match, or `--candidate` re-query). |
| `1` | `ambiguous_symbol` — the name matches more than one distinct symbol; the envelope lists the candidates. |
| `2` | `no_match` — no symbol carries the name (or the `--candidate` selector resolved to nothing). |
| `3` | `budget_too_small` — the `--max-tokens`/`--max-bytes` budget cannot hold even one whole record; the envelope carries `first_record_cost`. |

---

## eg query symbol

Find `Symbol` nodes by name.

```text
eg query symbol <NAME> --graph <PATH> [--at <COMMIT>] [--format json|text]
```

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `<NAME>` | yes | Exact symbol name to look up. |
| `--graph <PATH>` | yes | Graph JSONL produced by `eg scan` or `eg scan-history`. |
| `--at <COMMIT>` | no | Restrict to the single best record whose `git_commit` starts with this SHA prefix. Exit `1` with `error: ambiguous commit prefix` when the prefix matches more than one distinct commit SHA. Requires a history graph. |
| `--as-of <INSTANT>` | no | The symbol's version at the most recent commit at or before this RFC 3339 instant. Mutually exclusive with `--at`. |
| `--candidate <HANDLE>` | no | With `--at` / `--as-of` only: pick one symbol when the name is shared by several (see [Same-name symbols in time views](#same-name-symbols-in-time-views-adr-0007)). A candidate's `record_id` or `file_span_handle` (`path:start_line-end_line`). With neither selector, or with `--tx-as-of`, exits `1` with `unsupported_combination` (those lanes already list every symbol). |
| `--repo <SELECTOR>` | no | Restrict results to one repository (see [Repository scope](#repository-scope---repo-issue-67)). |
| `--role <ROLE>` | no | `all` (default), `production`, or `test`: keep only rows whose test-vs-production role matches (see [Test-vs-production role](#test-vs-production-role---role-issue-238)). |
| `--format` | no | `json` (default) or `text`. |

### JSON output fields

| Field | Type | Always present | Description |
|-------|------|----------------|-------------|
| `record_id` | string | yes | Stable BLAKE3-based record ID (`codegraph:v1:…`). |
| `schema_version` | number | yes | Record schema version for the returned `Symbol`; see [`docs/schema/schema-versioning.md`](../schema/schema-versioning.md). |
| `name` | string | yes | Symbol name. |
| `kind` | string | yes | Always `"Symbol"`. |
| `repo_relative_path` | string or null | yes | Repository-relative file path, e.g. `"src/lib.rs"`. |
| `span` | object or null | yes | Source span with `start_byte`, `end_byte`, `start_line`, `end_line`. |
| `visibility` | string | Rust declaration-surface symbols | Declaration visibility class from the closed set `public` / `crate` / `restricted` / `private`, derived from the source `pub` modifier (`pub(in path)` and `pub(super)` map to `restricted`; `pub(self)` and no modifier map to `private`). Present on Rust `fn` / method / `struct` / `enum` / `trait` / type-alias / `const` / `static` symbols extracted at issue #124 or later; absent on `impl` symbols and records from older graphs. |
| `signature` | string | Rust declaration-surface symbols | Normalized declaration header: item keyword through the end of the parameter list / return type / where-clause for callables (or the item header for type-defining items), body excluded, interior whitespace collapsed deterministically. Same presence rules as `visibility`. |
| `doc` | string | when the item has a doc comment | Doc-comment text (`///` or `/** */`) after redaction policy v1 (see [`docs/schema/redaction.md`](../schema/redaction.md)); a secret-shaped value is replaced by a `<REDACTED:class:hash>` marker. Omitted entirely when the item has no doc comment — never an empty string. |
| `role` | string | records extracted at issue #238 or later | Test-vs-production role: `"test"` or `"production"` (see [Test-vs-production role](#test-vs-production-role---role-issue-238)). Omitted on records from older graphs — unknown, never fabricated. |
| `git_commit` | string | only in history graphs | Full commit SHA for history-backed records. |
| `repository_id` | string | when attributable | Stable `Repository` record ID owning the row. Absent only for legacy graphs without repository topology. |
| `repository` | string | when attributable | Human-usable repository identity handle, e.g. `acme/widget`. |
| `result_complete` | boolean | yes | Completeness signal (issue #121): `true` for the full name lookup; `false` when `--at` / `--as-of` picked one version of the answered symbol from several. Distinct same-named symbols are never narrowed this way — they are `ambiguous_symbol`. |
| `total_matches` | number | only when narrowed | The answered symbol's version count before the `--at` / `--as-of` single-winner selection. |
| `applied_limit` | number | only when narrowed | `1` for the single-winner selection. |

### Same-name symbols in time views (ADR 0007)

`--at` and `--as-of` answer with **one** symbol, so a name shared by two or
more distinct symbols in one repository (`Foo::new` and `Bar::new`, both
named `new`) is never resolved by picking the first: the lane exits `1` with
an `ambiguous_symbol` envelope on stdout listing every candidate.

```json
{"ok":false,"error":{"code":"ambiguous_symbol","symbol_name":"new","message":"…","candidates":[{"record_id":"codegraph:v4:…","symbol_name":"new","repo_relative_path":"src/bar.rs","span":{"start_line":3,"end_line":9},"valid_time":"2026-02-01T00:00:00Z","file_span_handle":"src/bar.rs:3-9"},{"record_id":"codegraph:v4:…","symbol_name":"new","repo_relative_path":"src/foo.rs","span":{"start_line":12,"end_line":20},"valid_time":"2026-02-01T00:00:00Z","file_span_handle":"src/foo.rs:12-20"}]}}
```

Candidates are ordered by path, start line, record ID. Re-run with
`--candidate <record_id|file_span_handle>` to pick one; a handle that names no
symbol in view exits `2` with a `no_match` envelope carrying `candidate`.
`--package`, `--role`, and `--repo` narrow the candidates first, so they can
resolve the ambiguity too.

Which symbols are "in view": each identity (stable record ID) collapses to its
newest version at or before the commit / instant, and the identities whose
newest version is the newest overall are kept. History replay re-emits every
live symbol at every commit, so a symbol removed (or moved to a new file)
before the instant is not in view and does not make the answer ambiguous — but
it is never hidden: `--candidate <its record_id>` still returns its last
version. `--tx-as-of` and the plain lookup are list lanes and print every
symbol, so they are unaffected. The same rule backs the MCP `symbol_at` tool
and the `--daemon` route.

### Example

```sh
eg scan . --out g.jsonl
eg query symbol scan_repository --graph g.jsonl
```

```json
{"record_id":"codegraph:v1:abc...","schema_version":1,"name":"scan_repository","kind":"Symbol","repo_relative_path":"src/lib.rs","span":{"start_byte":0,"end_byte":500,"start_line":51,"end_line":71},"visibility":"public","signature":"fn scan_repository(repo_path:impl AsRef<Path>)->Result<Graph>","doc":"Scans a repository working tree into a code graph."}
```

---

## eg query symbols

Find `Symbol` nodes by **partial name** — a literal substring or an anchored
`*` glob — against the structural store, with no embedding model or `--embed`
store required (issue #102).

```text
eg query symbols <PATTERN> --graph <PATH> [--case-insensitive] [--at-head | --all-history] [--repo <SELECTOR>] [--package <NAME>] [--format json|text]
```

### Pattern semantics

| Pattern | Meaning | Example matches |
|---------|---------|-----------------|
| no `*` | Literal substring anywhere in the name. | `handle_` matches `handle_input`, `try_handle_x`. |
| contains `*` | Anchored glob over the **whole** name: each `*` matches any (possibly empty) run of characters; every other character is literal. | `handle_*` (prefix), `*_sink` (suffix), `Embedded*Adapter`. |

No other metacharacters are supported: this slice is literal substring plus
`*` glob only — full regular expressions and fuzzy/typo-tolerant ranking are
out of scope. An empty pattern is rejected as malformed (exit `1`).

Matching is **case-sensitive by default**; pass `--case-insensitive` to
compare both sides Unicode-lowercased.

Only `Symbol` node names are searched. Comments, string literals, and doc
text never produce a match — the false-positive class a raw `rg` search
cannot avoid.

### Corpus and deleted symbols (issue #585)

Over a `scan-history` store the lane is **HEAD-anchored by default**, in
parity with [`eg query symbol`](#eg-query-symbol): each live symbol is listed
**once**, at the version current at its repository's stamped HEAD (so its span
is HEAD's, never an older commit's). A matching symbol the current code no
longer has is never listed as live and never hidden: it comes back once, after
the live rows, as a `"status": "deleted"` row carrying the same `deletion`
object `eg query symbol` emits (`basis: commit` / `refresh` /
`absent_at_head`). Every row discloses `corpus_mode`, `corpus_mode_source` and
`corpus_disclaimer`.

| Flag | Corpus | Rows |
|------|--------|------|
| (none) | `head_anchored` (`single_snapshot` over a plain `eg scan`) | One HEAD row per live symbol, then one `deleted` row per removed symbol. |
| `--at-head` | `head_anchored` | Same as the default, made explicit. |
| `--all-history` | `union` | One row per historical version, deleted code included, no deletion markers. |

`--at-head` and `--all-history` together exit `1` with an
`unsupported_combination` envelope. Over a plain snapshot store (`eg scan`)
there are no commits, so the only deletions are the ones `eg refresh`
tombstoned from the working tree: those come back as `deleted` rows with
`basis: refresh`, never as live rows.

A deleted row keeps its repository even after `eg refresh` tombstoned the
containment edges that tied it to one: its owner is recovered from those
recorded edges (over `--data-dir`, from the store's tombstoned-edge parents),
so `--repo` keeps a deleted match its repository really owns, in both
`query symbol` and `query symbols`. A deleted row is never a second live
owner of a `--package`; it names its own repository instead.

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `<PATTERN>` | yes | Substring or anchored `*`-glob name pattern (must be non-empty). |
| `--graph <PATH>` | one of | Graph JSONL produced by `eg scan` or `eg scan-history`. |
| `--data-dir <DIR>` | one of | Embedded `AletheiaDB` store. Structural records only — the store does **not** need `--embed`. |
| `--case-insensitive` | no | Lowercase both pattern and names before matching. |
| `--at-head` | no | Force the HEAD-anchored corpus (the default over a `scan-history` store). |
| `--all-history` | no | List the union of every commit snapshot, one row per version. |
| `--repo <SELECTOR>` | no | Restrict results to one repository (see [Repository scope](#repository-scope---repo-issue-67)). |
| `--package <NAME>` | no | Restrict results to one owning Cargo package (see [Owning-package scope](#owning-package-scope---package-issue-117)). |
| `--format` | no | `json` (default) or `text`. |

### Output

Rows have the same shape and fields as [`eg query symbol`](#eg-query-symbol):
`record_id`, `schema_version`, `name`, `kind`, `repo_relative_path`, `span`,
the declaration-surface fields when present, `git_commit` for temporal
(history-graph) records, repository identity, and
`extraction_completeness`.

Output is deterministic and byte-stable: identical inputs produce identical
bytes, with live rows sorted by `(repo_relative_path, span.start_line,
record_id)` ascending, then deleted rows in the same order.

### Exit codes

Same contract as the other query subcommands, so a no-match is never
conflated with a store-absent or malformed-input condition:

| Code | Meaning |
|------|---------|
| `0` | At least one symbol matched and was printed. |
| `1` | Error: missing/malformed store, both or neither of `--graph`/`--data-dir`, empty pattern, unknown/ambiguous `--repo` selector. Stderr carries the message; stdout stays empty. |
| `2` | No symbol name matched the pattern. Stderr says `no match found for pattern ...`; stdout stays empty. |

### Example

```sh
eg scan . --out g.jsonl
eg query symbols 'handle_*' --graph g.jsonl
```

```json
{"record_id":"codegraph:v1:abc...","schema_version":1,"name":"handle_input","kind":"Symbol","repo_relative_path":"src/alpha.rs","span":{"start_byte":0,"end_byte":100,"start_line":10,"end_line":20},"extraction_completeness":"complete"}
{"record_id":"codegraph:v1:def...","schema_version":1,"name":"handle_request","kind":"Symbol","repo_relative_path":"src/beta.rs","span":{"start_byte":0,"end_byte":100,"start_line":30,"end_line":40},"extraction_completeness":"complete"}
```

This subcommand is **CLI-only** in this slice: the daemon exposes no
partial-name verb (see
[`docs/schema/daemon-query.md`](../schema/daemon-query.md)), and it does not
accept `--at`/`--as-of`/`--tx-as-of` temporal selectors or `--daemon`
routing; use `eg query file --at` or `eg query symbol --at` for a
commit-pinned view.

---

## eg query file

List all `Symbol` nodes defined in a file, resolved through `DEFINES` edges.

```text
eg query file <PATH> --graph <PATH> [--at <COMMIT> | --as-of <RFC3339>] [--role all|production|test] [--format json|text]
```

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `<PATH>` | yes | Repository-relative file path, e.g. `src/lib.rs`. |
| `--graph <PATH>` | yes | Graph JSONL to query. |
| `--at <COMMIT>` | no | Pin the listing to the file's recorded state at this commit SHA or unique prefix (issue #158). Requires a `scan-history` store. Mutually exclusive with `--as-of`. |
| `--as-of <RFC3339>` | no | Pin the listing to the file's recorded state at the most recent commit at or before this instant (valid-time axis). Mutually exclusive with `--at`. |
| `--tx-as-of <RFC3339>` | no | Reserved for `query file`: always returns a `not_implemented` error envelope and exit `1`, never a silently coerced result. Transaction time currently covers `query symbol` only (issue #66). |
| `--repo <SELECTOR>` | no | Restrict results to one repository. A matching path in another repository is excluded and reported only through the `excluded_other_repositories` stderr diagnostic. |
| `--role <ROLE>` | no | `all` (default), `production`, or `test`: keep only symbol rows whose test-vs-production role matches (see [Test-vs-production role](#test-vs-production-role---role-issue-238)). |
| `--format` | no | `json` (default) or `text`. |

### JSON output fields

Same fields as `eg query symbol` (see above), except the declaration-surface fields `visibility`, `signature`, and `doc`, which are omitted from file listing rows to keep the per-file answer lean — use `eg query symbol <NAME>` for a symbol's contract. Results are sorted by `span.start_line` ascending, then `record_id`.

`crate_attribution` (issue #117) is a **file-level** fact — every symbol in one file shares one owning package — so it is carried on the **first row of each distinct value**, in the spirit of file-level `diagnostics`. Per distinct value rather than once per answer because "the file" is not globally unique: a repo-relative path can exist in several repositories, and over a `scan-history` graph its owning package can change between commits. Every emitted value is therefore a fact about the row it rides on. It is not omitted: the lane has no envelope, so dropping it would remove the owning-package fact from the entire answer rather than merely deduplicating it.

### File snapshot at a point in time (`--at` / `--as-of`, issue #158)

`--at <COMMIT>` / `--as-of <RFC3339>` reconstruct the deterministic set of
symbols the file defined **at that point**, from a `scan-history` graph or an
embedded store — no network, no re-parsing of `git show` output, no working-tree
reads. `scan-history` records a full snapshot at every commit, so a symbol
tombstoned at or before the selected point simply has no snapshot there and can
never leak into the result; spans and names are the recorded state as-of the
point, not the current tree. The answer is code-facts only (`File`/`Symbol`/
`Commit` history records) — agent observations, project/task, artifact, and
verification records are never mixed in.

```sh
# Replay history first (reads Git objects only, never mutates the checkout)
eg scan-history . --out history.graph.jsonl

# What symbols did src/parser.rs define at commit 4f0c2b1?
eg query file src/parser.rs --graph history.graph.jsonl --at 4f0c2b1

# ... and as of an instant (most recent commit at or before it)?
eg query file src/parser.rs --graph history.graph.jsonl --as-of 2026-01-02T00:00:00Z
```

Unlike the current-state listing, the point-in-time answer is a **single JSON
envelope** (not JSONL rows), byte-identical across repeated runs:

```json
{
  "ok": true,
  "path": "src/parser.rs",
  "at": "4f0c2b1",
  "as_of": null,
  "resolved_commit": "<full SHA the answer was computed against>",
  "resolved_valid_time": "2026-01-01T00:00:00Z",
  "file_record_id": "codegraph:v5:...",
  "file_schema_version": 5,
  "symbols": [
    {
      "record_id": "codegraph:v5:...",
      "schema_version": 5,
      "name": "parse",
      "kind": "Symbol",
      "symbol_kind": "function",
      "repo_relative_path": "src/parser.rs",
      "span": { "start_byte": 0, "end_byte": 30, "start_line": 1, "end_line": 1 },
      "commit": "<resolved full SHA>",
      "valid_time": "2026-01-01T00:00:00Z",
      "role": "production"
    }
  ],
  "returned": 1,
  "diagnostics": []
}
```

Every row carries a stable record ID plus a repo-relative file/span handle
resolved as-of the point (module-level symbols without a span carry a
documented `absent_span_reason`), and the envelope records the resolved
commit/instant it was computed against. Output is bounded and redaction-safe:
record IDs, commit handles, paths, spans, and counts only — never raw source
text, patch hunks, or commit-message bodies. Each symbol row also carries its
test-vs-production `role` (issue #238; omitted on rows whose record predates
it), and `--role` narrows the reconstructed set — a filter that empties a
non-empty set is reported as an `empty_role_set` diagnostic, not a silent
empty answer.

Not-found is never conflated with empty: a file that existed at the point but
defined zero symbols returns `ok: true` with an explicit `empty_symbol_set`
diagnostic (exit `0`), while an unknown path or a path that did not exist at
the point fails with a machine-readable error and exit `2`.

In a shared multi-repository store, `--as-of` resolves the instant on the
queried path's **own repository timeline**: an unrelated repository's newer
commit never wins the at-or-before race, so it cannot make the file look
absent at a commit its repository never had. When more than one repository
records the same path, an unscoped `--as-of` query fails closed with
`ambiguous_repository` (rerun with `--repo <SELECTOR>`), matching the
issue #67 contract for single-answer time views.

#### Exit codes for `--at` / `--as-of`

Failures print `{"ok":false,"error":{"error_type":...}}` to stdout — never a
fabricated symbol, never an empty success:

| Condition | `error_type` | Exit |
|-----------|--------------|------|
| Resolved point (including an `empty_symbol_set` result) | — | `0` |
| Path matches nothing at any recorded commit | `unknown_path` | `2` |
| Path known to history but absent at the resolved point | `file_absent_at_point` | `2` |
| Commit prefix matches nothing | `missing_commit` | `2` |
| Store has no commit history (plain `scan` graph) | `empty_history` | `2` |
| `--as-of` instant is not valid RFC 3339 | `invalid_instant` | `2` |
| No commit at or before the `--as-of` instant | `no_commit_at_or_before_instant` | `2` |
| `--at` combined with `--as-of` | — (flag conflict, clap) | `2` |
| Commit prefix matches multiple commits | `ambiguous_commit_prefix` | `1` |
| Unscoped path+commit collision across repositories | `ambiguous_repository` | `1` |
| `--tx-as-of` supplied | `not_implemented` (as `error.code`) | `1` |

#### When to use which temporal tool

- **`eg query file <PATH> --at/--as-of`** — you have a *path* and want its
  past symbol set; you do not yet know the symbol names.
- **`eg query symbol <NAME> --at/--as-of`** — you already know the *name* and
  want that one symbol's state at a point.
- **`eg query lifeline` (issue #96)** — one symbol's full lifecycle across all
  history, not a per-file snapshot.
- **`eg query origin` (issue #159)** — the commit that *introduced* one
  symbol, plus the PR / issue / review whose `merge_commit_sha` equals it;
  not a timeline and not line blame.
- **`eg query deltas <BASE> <HEAD>` (issue #118)** — what changed *between* two
  commits, not what existed *at* one.
- **`eg query symbol --tx-as-of` (issue #66)** — what the *store* knew at a
  transaction instant; the file listing has no transaction-time view yet.
- **`git show <COMMIT>:<PATH>`** — raw file bytes at a commit; you must
  re-parse them and re-filter same-name/comment/string noise yourself, with no
  stable record IDs to join against the graph.

---

## eg query who

Find who last changed a symbol (issue #116).

```text
eg query who <NAME> --graph <PATH> [--at <COMMIT> | --as-of <RFC3339>] [--repo <SELECTOR>] [--format json|text]
```

Answers "who last changed `<NAME>`" by returning the Git author of the most
recent commit at or before the queried point in history that actually changed
the symbol (following file renames), together with the commit SHA and the
symbol's repo-relative file handle. Requires a history graph produced by
`eg scan-history`: a plain `eg scan` graph carries no `Commit` records and
yields a no-match exit `2`.

Authorship is a **deterministic VCS-derived fact**, not an agent-authored
observation: `eg scan-history` records the normalized Git author identity
(`author_name` + `author_email`, from the commit's `%an` / `%ae` author
metadata) on every `Commit` record, on its own fields distinct from the
`author_time` timestamp in the temporal metadata. It states who empirically
made a change; it is **not an ownership claim** — it asserts nothing about
declared ownership, responsibility, or review authority (CODEOWNERS-style
declarations answer a different question). Repeated `eg scan-history` runs of
an unchanged repository reproduce the author fields byte-for-byte.

`author_email` is **redaction-eligible** PII: a local store retains the raw
address at rest, while evidence-bundle export always scrubs it to a
`<REDACTED:email:hash_prefix>` marker
(see [`docs/schema/redaction.md`](../schema/redaction.md) and
[`bundle.md`](bundle.md)).

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `<NAME>` | yes | Exact symbol name to look up. |
| `--graph <PATH>` | one of | History graph JSONL produced by `eg scan-history`. Mutually exclusive with `--data-dir`. |
| `--data-dir <DIR>` | one of | Embedded `AletheiaDB` store populated from a history graph. Mutually exclusive with `--graph`. |
| `--at <COMMIT>` | no | Report authorship as of this commit SHA or unique prefix (valid-time axis). Exit `1` on an ambiguous prefix. Mutually exclusive with `--as-of`. |
| `--as-of <RFC3339>` | no | Report authorship at the most recent commit at or before this instant (valid-time axis). Mutually exclusive with `--at`. |
| `--tx-as-of <RFC3339>` | no | Reserved for `eg query who`; exits `1` with an error rather than silently ignoring the flag. |
| `--repo <SELECTOR>` | no | Restrict results to one repository (see [Repository scope](#repository-scope---repo-issue-67)). |
| `--repo-path <DIR>` | no | Working-tree path for the non-fatal `freshness` code (see [Store freshness](#store-freshness---repo-path-issue-82)). |
| `--format` | no | `json` (default) or `text`. |

Without a temporal selector the answer is computed at HEAD. With `--at` /
`--as-of` authorship is reported **as-of the queried point in history**, scoped
to the HEAD lineage — the same valid-time semantics as `eg query symbol`
([`docs/schema/temporal-selectors.md`](../schema/temporal-selectors.md)).

### JSON output fields

| Field | Type | Always present | Description |
|-------|------|----------------|-------------|
| `symbol_name` | string | yes | The queried symbol name. |
| `commit_sha` | string | yes | Full SHA of the most recent commit at or before the queried point that changed the symbol — the citable commit handle. |
| `author_name` | string | when recorded | Git author display name from that commit. |
| `author_email` | string | when recorded | Git author email address from that commit. Redaction-eligible PII (see above). |
| `valid_time` | string | yes | Committer timestamp of that commit (valid-time axis). |
| `repo_relative_path` | string or null | yes | Repository-relative file path of the symbol — the citable file handle. |
| `freshness` | string | with `--repo-path` | Non-fatal store-freshness code (`fresh` / `stale_head` / `stale_dirty` / `unknown`). |
| `last_change_basis` | string | when not known | `at_or_before_window_start`: the parent of the commit is outside the indexed history. `last_in_merge`: several commits of one merge changed the file, and this is the last of them (a store of [the new engine](../schema/lanes.md) only). In both cases an earlier commit can be the last change. |

### Example

```sh
eg scan-history . --out history.graph.jsonl
eg query who scan_repository --graph history.graph.jsonl
eg query who scan_repository --graph history.graph.jsonl --as-of 2026-01-02T00:00:00Z
```

```json
{"symbol_name":"scan_repository","commit_sha":"83fa99...","author_name":"Jane Dev","author_email":"jane@example.com","valid_time":"2026-01-01T12:00:00Z","repo_relative_path":"src/lib.rs"}
```

---

## eg query drift

Find `SemanticDrift` nodes ranked by cosine-distance score descending.

> **No `eg` command writes `SemanticDrift` records** (issue #675). `eg
> scan-history`, `eg init` and `eg ingest --embed` do not compute drift, and
> `eg eval-drift` scores its calibration corpus without storing records. This
> lane answers only over records an external producer wrote in the
> [semantic drift schema](../schema/semantic-drift.md). On any other graph or
> store it exits 2 and says so. For structural changes between two commits, use
> [`eg query deltas`](deltas.md).

```text
eg query drift --graph <PATH> [--limit N] [--format json|text]
eg query drift --data-dir <DIR> [--limit N] [--format json|text]
```

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `--graph <PATH>` | one of | Graph JSONL that holds `SemanticDrift` records from an external producer. |
| `--data-dir <DIR>` | one of | Embedded store into which such a graph was ingested. |
| `--limit N` | no | Maximum results (default `10`). Bounds the scoped result set when `--repo` is supplied. |
| `--repo <SELECTOR>` | no | Restrict results to drift records whose target belongs to one repository. |
| `--format` | no | `json` (default) or `text`. |

### JSON output fields

| Field | Type | Always present | Description |
|-------|------|----------------|-------------|
| `record_id` | string | yes | Stable record ID for the `SemanticDrift` node. |
| `schema_version` | number | yes | Record schema version for the returned `SemanticDrift`; see [`docs/schema/schema-versioning.md`](../schema/schema-versioning.md). |
| `before_commit` | string | yes | Commit SHA for the earlier embedding. |
| `after_commit` | string | yes | Commit SHA for the later embedding. |
| `before_valid_time` | string | yes | Valid time for the earlier embedding. |
| `after_valid_time` | string | yes | Valid time for the later embedding. |
| `prior_record_id` | string | yes | Prior codegraph File/Symbol record ID. |
| `target_record_id` | string | yes | Later codegraph File/Symbol record ID. |
| `metric_kind` | string | yes | Drift metric, e.g. `cosine_distance`. |
| `score` | number | yes | Cosine distance as a JSON number. Higher = more drift. |
| `selection_threshold` | number | yes | Threshold that selected this drift record. |
| `selection_basis` | string | yes | Selection policy, e.g. `threshold_only`. |
| `embedding_model_provider` | string | yes | Provider or boundary that supplied the model. |
| `embedding_model_name` | string | yes | Embedding model name. |
| `embedding_model_version` | string | yes | Pinned model version. |
| `embedding_model_dim` | number | yes | Embedding dimension. |
| `embedding_model_content_hash` | string | yes | Model content hash or `unknown`. |
| `repo_relative_path` | string or null | when resolvable | Path of the drift target, resolved from `DRIFTS_FROM` edges. |
| `name` | string or null | when resolvable | Name of the drift target. |
| `repository_id` | string | when attributable | Stable `Repository` record ID of the drift target's repository. |
| `repository` | string | when attributable | Human-usable repository identity handle. |
| `result_complete` | boolean | yes | Completeness signal (issue #121): `false` when the `--limit` cap narrowed the ranked pool. |
| `total_matches` | number | only when narrowed | Drift candidate count before the `--limit` cut (after repository scoping). |
| `applied_limit` | number | only when narrowed | The effective `--limit` that narrowed the answer. |

Ties in `score` are broken by `record_id` ascending. Drift records from
different repositories are never merged: each row carries its own repository
identity.

---

## eg query cost

Per-run agent cost rollup from imported trajectory `CostUsage` records
(issue #132).

```text
eg query cost --graph <PATH> [--task <HANDLE>] [--session <ID>] [--verification verified|failed] [--limit N] [--format json|text]
eg query cost --data-dir <DIR> [--task <HANDLE>] [--session <ID>] [--verification verified|failed] [--limit N] [--format json|text]
```

One row per `AgentRun` whose source trajectory `info` block carried any
cost, token, or duration field. Values are verbatim from the transcript;
absent values are `null` (unknown), never zero. Cost figures are
transcript-derived claims, never deterministic code facts: every row carries
`derivation: "transcript_derived"` and `trust_class: "other"`, and the
envelope carries the epistemic disclaimer verbatim.

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `--graph <PATH>` | yes (one of) | Graph JSONL, e.g. from a `.traj` import. |
| `--data-dir <DIR>` | yes (one of) | Embedded `AletheiaDB` data directory. |
| `--task <HANDLE>` | no | Restrict to runs whose task handle starts with this prefix. The handle is the BLAKE3 hash of the trajectory's task text; copy it from a previous `eg query cost` row. |
| `--session <ID>` | no | Restrict to the session with this ID (exact or leading prefix). |
| `--verification verified\|failed` | no | Restrict by the run's recorded verification outcome. |
| `--limit N` | no | Maximum rows returned (default `100`, max `1000`). Totals always cover the full filtered set; `totals.rows_truncated` reports truncation. |
| `--format` | no | `json` (default) or `text`. |

### JSON output fields

| Field | Type | Always present | Description |
|-------|------|----------------|-------------|
| `ok` | boolean | yes | `true` on success. |
| `lane` | string | yes | `"cost"`. |
| `disclaimer` | string | yes | The standing epistemic disclaimer, verbatim. |
| `rows` | array | yes | Per-run rows, sorted by `record_id` ascending, truncated to `--limit`. |
| `totals` | object | yes | Aggregate sums over the full filtered set (pre-limit). |
| `diagnostics` | array | yes | Non-fatal diagnostics, sorted by `record_id`. |

Row fields: `record_id`, `run_id` (resolved via the `AuthoredBy` edge),
`session_id`, `source_handle` (`path:blake3`), `model_name`,
`task_handle`, `verification_outcome`, `actual_cost_usd`, `total_cost_usd`,
`baseline_cost_usd`, `baseline_cost_model`, `prompt_tokens`,
`cache_read_tokens`, `completion_tokens`, `duration_secs`,
`derivation` (`"transcript_derived"`), `trust_class` (`"other"`).

`totals` fields: `matching_rows` (filtered rows before `--limit`),
`rows_truncated`, and sums `actual_cost_usd`, `total_cost_usd`,
`baseline_cost_usd`, `prompt_tokens`, `cache_read_tokens`,
`completion_tokens`, `duration_secs`. A sum is `null` when no matching row
carries that measurement — an empty or all-unknown set never sums to zero.

`CostUsage` records whose `text` is not the canonical transcript-derived
payload (e.g. the per-turn Codex/Claude-Code shapes from issue #21) are
excluded from rows and reported as `unrecognized_cost_payload` diagnostics —
never silently dropped and never misread as run-level cost.

---

## eg query semantic

Find code nodes by natural-language similarity using dense vector embeddings.

```text
eg query semantic <QUERY> --data-dir <DIR> [--limit N] [--format json|text]
```

The query string is embedded with the same model used during ingest and compared against stored vectors using cosine similarity. Results are returned in the canonical total order — score descending, then `record_id` ascending — applied to the full candidate pool before the `--limit` cut, so tied rows never swap positions across runs. See [Result ordering contract (issue #199)](#result-ordering-contract-issue-199).

The embedded store **must** have been populated with `eg ingest --embed`. A store created without `--embed` contains no embedding vectors and returns no results.

### Vector-space compatibility gate (issue #104)

**BREAKING CHANGE (issue #104):** every `--embed` store created before this
change carries no recorded embedding-model identity, so semantic queries against
it now refuse with `embedding_identity_unrecorded` (exit `7`) instead of
returning results whose vector-space compatibility was never verified. Re-ingest
with `--embed` to record the identity. See
[`semantic-index-identity.md`](semantic-index-identity.md).

Before the query is embedded, `eg query semantic` verifies that the query
embedder's model identity matches the identity recorded for the store's vector
index. Two different models can share a dimension, so a dimension check alone
would let a model swap, cache change, or version bump produce a cosine ranking
computed **across incompatible vector spaces** and return it as a confident
answer.

When the identities match, ranking, scores, ordering, and the `SemanticResult`
row fields are unchanged by the check — but every answer now starts with the
[embedding-provenance envelope](#embedding-provenance-envelope-issue-243)
(issue #243), which is additive and appears once per answer, not per row. When
they do not match, the query is refused with a stable machine-readable envelope
on stdout and a distinct nonzero exit code — never a ranked result list:

| Exit | `code` | Condition |
|------|--------|-----------|
| `7` | `embedding_identity_unrecorded` | Index exists but records no model identity (legacy store); compatibility is unverifiable. |
| `8` | `embedding_identity_ambiguous` | Index records more than one distinct producing model. |
| `9` | `embedding_dimension_mismatch` | Index and query embedder produce different dimensionalities. |
| `10` | `embedding_model_mismatch` | Same dimension, different model. |

`eg query semantic-memory` and `eg query semantic-context` read the same shared
vector index and apply the same gate. So does the daemon path (#59/#53):
`--daemon` sends the query embedder's identity with the vector, the daemon's
`semantic_search` verb runs the same verdict, and the CLI prints the same
refusal envelope with the same exit code. The MCP `search_code` tool returns
the same refusal object.

Read the indexed identity with `eg inspect --data-dir <DIR>`. The full contract,
envelope shape, and the re-ingest workflow are documented in
[`docs/cli/semantic-index-identity.md`](semantic-index-identity.md).

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `<QUERY>` | yes | Natural-language search text, symbol name, or code snippet. |
| `--data-dir <DIR>` | yes | Embedded `AletheiaDB` store created by `eg ingest --adapter embedded --embed`. `--graph` is not accepted by this subcommand. |
| `--limit N` | no | Maximum number of results (default `10`). Bounds the scoped result set when `--repo` is supplied. |
| `--repo <SELECTOR>` | no | Restrict retrieval leads to one repository. |
| `--embed-model <MODEL>` | no | Model used to vectorize the query text: a local model directory, or a Hugging Face id from the local cache only (never downloaded; issue #167). Defaults to the built-in model. The store's #104 identity must match the resolved model — e.g. after `eg re-embed --model <m>`, query with `--embed-model <m>`. With `--daemon` the model runs locally and its identity travels with the vector, so the daemon gates on it. |
| `--tx-as-of <INSTANT>` | no | Answer as the store knew it at an RFC 3339 instant on its own commit clock (see `docs/feature-contracts.md`, "`eg query semantic --tx-as-of`"). Works with `--daemon`: the daemon answers from a private copy of the store it serves, with the same outcomes and exit codes. |
| `--format` | no | `json` (default) or `text`. |

### JSON output fields

One JSON object per line (JSONL). The default output format is `json`. Field names are stable across releases.

| Field | Type | Always present | Description |
|-------|------|----------------|-------------|
| `record_id` | string | yes | Stable BLAKE3-based record ID (`codegraph:v1:…`). Safe to cite, log, and pass to other `eg` commands. |
| `score` | number | yes | Cosine similarity score (0.0–1.0). Higher = more similar to the query. |
| `name` | string | when available | Symbol or file name from the matched record. Absent when the record has no name field. |
| `repo_relative_path` | string | when available | Repository-relative file path, e.g. `"src/lib.rs"`. Absent when the record has no path field. |
| `span` | object | when available | Source span: `start_byte`, `end_byte`, `start_line`, `end_line` (all integers). Absent when the record has no span. |
| `repository_id` | string | when attributable | Stable `Repository` record ID owning the row. |
| `repository` | string | when attributable | Human-usable repository identity handle. |
| `confidence_band` | string | yes | Per-row confidence band (issue #263): `\"strong\"` when `score >= 0.39`, else `\"weak\"`. A pure deterministic function of `score`. |
| `selection_threshold` | number | yes | The calibrated confident threshold (`0.39`) this row was judged against. |
| `selection_basis` | string | yes | How the threshold was set: `\"corpus_calibrated_confidence_floor\"`; mirrors drift's `selection_basis`. |
| `result_complete` | boolean | yes | Completeness signal (issue #121): `false` when the `--limit` top-k cut narrowed the candidate pool. |
| `total_matches` | number | only when narrowed | Candidate count before the `--limit` cut (after repository scoping). |
| `applied_limit` | number | only when narrowed | The effective `--limit` that narrowed the answer. |

Every non-empty JSON answer additionally carries a top-level `{"confidence": {...}}` answer line between the embedding-provenance envelope and the result rows — the calibrated answer-level verdict (issues #263, #221). It is a separate JSONL line, not a row field; see "Confidence verdicts" below for its contract.

Machine consumers must depend only on the fields listed above. Additional fields may be added in future releases; removing or renaming any of the fields above constitutes a breaking contract change and requires a version bump.

### Embedding-provenance envelope (issue #243)

Every `eg query semantic` answer starts with one embedding-provenance envelope,
printed exactly once ahead of the confidence verdict line and result rows (or
ahead of nothing on a no-result answer). The envelope names the
model that embedded the query and the model identity recorded when the vector
index was built, so a score is never silently incomparable across embedding
spaces. `SemanticResult` row fields are unchanged; the envelope is additive.

JSON answers keep their JSONL contract: the first line is a single-key object,
followed by one `SemanticResult` object per line:

```json
{"embedding_provenance":{"query_model":{"provider":"aletheiadb_re_export","name":"sentence-transformers/all-MiniLM-L6-v2","version":"0.1.0","dim":384,"content_hash":"unknown"},"index_model":{"provider":"aletheiadb_re_export","name":"sentence-transformers/all-MiniLM-L6-v2","version":"0.1.0","dim":384,"content_hash":"unknown"},"metric":"cosine","index_fingerprint":"9f2c…","model_match":true,"mismatch_fields":[]}}
{"record_id":"codegraph:v1:abc123","name":"…","score":0.9231,…}
```

Text answers start with one header line instead:

```text
embedding_provenance: provider=aletheiadb_re_export name=sentence-transformers/all-MiniLM-L6-v2 version=0.1.0 dim=384 metric=cosine index_fingerprint=9f2c… model_match=true mismatch_fields=none index_model=[name=sentence-transformers/all-MiniLM-L6-v2 version=0.1.0 dim=384]
```

| Field | Type | Meaning |
|---|---|---|
| `query_model` | object | Identity of the model that produced the query vector: `provider`, `name`, `version`, `dim`, `content_hash`. Derived from the actual embedded query, not from configuration. |
| `index_model` | object or `null` | Identity recorded when the vector index was built. `null` when the store carries no vector index (never `--embed`ed). |
| `metric` | string | Similarity metric the ranking used: always `"cosine"`. The `score` on every row is a cosine similarity. |
| `index_fingerprint` | string | BLAKE3 fingerprint (64 lowercase hex chars) of the index-producing model identity, or of the literal marker `absent` when the store has no vector index. |
| `model_match` | boolean | Whether the query model identity matches the index identity exactly. A mismatch is reported here explicitly — never as silently incomparable scores. (When the mismatch is one the compatibility gate refuses, the query is still refused with exits `7`–`11` before any answer is produced; see below.) |
| `mismatch_fields` | string[] | Fields where the query and index identities differ (`provider`, `name`, `version`, `dim`, `content_hash`), in declaration order. Empty on match, and empty when there is no index identity to compare against. |

The envelope is emitted on **every** answer shape, including the no-result
(exit `2`) and never-embedded-store (exit `2`) answers, where `index_model`
is `null` and `model_match` is `false`. Re-running an identical query against
an unchanged store with the same model reproduces the envelope byte-for-byte:
field order is fixed and no timestamps or paths are included.

#### Drift detection via field comparison

No new CLI verb is needed to detect model drift; compare the envelope fields
across runs:

1. Capture the envelope line: `eg query semantic "…" --data-dir <DIR> | head -n 1`.
2. Compare `index_fingerprint` between runs. A changed fingerprint means the
   index was rebuilt under a different model identity — that is the drift
   signal. Two stores embedded with the same model share a fingerprint; it is
   an index-*identity* fingerprint, not a store-content fingerprint, and it
   deliberately contains no filesystem paths, so it stays comparable across
   machines and data-dir renames.
3. For the details behind a changed fingerprint, compare `index_model`
   field-by-field (`name`, `version`, `dim`, …) and read `model_match` /
   `mismatch_fields` for the query-vs-index verdict on the latest run.

The `--daemon` lane prints the same envelope: the daemon's `semantic_search`
verb result carries `embedding_provenance`, built from the same store/index
that produced the ranking, and the CLI re-serializes it through the identical
printer, so the bytes match the embedded lane field-for-field. (The daemon
assumes the query vector came from the default local embedder — the CLI is
currently the only producer of these vectors.) There is not yet a
semantic-search MCP tool (that is issue #181); when it lands on the daemon
verb it will inherit this envelope unchanged.

### No-result and missing-embedding behavior

| Condition | Exit code | Stderr message | Operator action |
|-----------|-----------|----------------|-----------------|
| Store directory does not exist | `1` | `embedded store not found … run ingest` | Create the store: `eg ingest --adapter embedded --data-dir <DIR> [--embed]`. |
| Store has no vector index at all (never `--embed`ed) | `2` | `no results — store may not have embeddings (re-run ingest with --embed)` | Re-run ingest: `eg ingest --adapter embedded --data-dir <DIR> --embed`. Reported by the issue #104 gate before the model is loaded. |
| `semantic_search` returns no matches | `2` | `no results — store may not have embeddings (re-run ingest with --embed)` | Re-run ingest: `eg ingest --adapter embedded --data-dir <DIR> --embed`. |
| Query embedder does not match the indexed model | `7` / `8` / `9` / `10` | `semantic query refused: …` plus a machine-readable envelope on stdout | See [`docs/cli/semantic-index-identity.md`](semantic-index-identity.md); the remedy is always re-ingest, never editing the store. |

Exit code `2` is also returned when the query produced no cosine-similar results above the search threshold. This is semantically equivalent to "no match" in other query subcommands.

### `--format text`

`--format text` emits one human-readable line per result for terminal use, for example:

```text
scan_repository score=0.9500 @ src/lib.rs:51
```

A non-empty text answer opens with the embedding-provenance header line and
then prints the confidence verdict on its own line —
`confidence: confident (best score 0.6191; confident threshold 0.39; weak
threshold 0.34; 42 candidates; basis corpus_calibrated_confidence_floor)` —
before the result rows (see "Confidence verdicts").

The exact format of `--format text` output is **not stable** and must not be parsed by scripts or agents. Use `--format json` for machine-readable output with stable field names.

### Example

```sh
eg ingest graph.jsonl --adapter embedded --data-dir .egregore-semantic --embed
eg query semantic "write nodes to database storage" --data-dir .egregore-semantic
```

```json
{"record_id":"codegraph:v1:abc123","name":"EmbeddedAletheiaSink::write_record","repo_relative_path":"src/sink/embedded.rs","score":0.9231,"span":{"start_byte":4096,"end_byte":5200,"start_line":142,"end_line":168}}
```

The `record_id` is stable across re-scans of the same commit and can be cited in agent-memory records. The `repo_relative_path` and `span` together give a file and line-range handle that agents can pass directly to editor tools or other `eg` commands.

### Confidence verdicts (issues #263, #221)

Every non-empty `eg query semantic` answer is stamped with a top-level
confidence verdict — a calibrated, deterministic judgment of whether the
ranked rows are trustworthy. The verdict is a pure function of the best
row's score, so identical store + query + model yields a byte-identical
verdict on every run and on both transports (embedded CLI and
`--daemon`).

JSON answers print the verdict as the first line after the
`embedding_provenance` line:

```json
{"confidence":{"verdict":"confident","best_score":0.6191,"total_candidates":42,"confident_threshold":0.39,"weak_threshold":0.34,"selection_basis":"corpus_calibrated_confidence_floor"}}
```

Text answers print one leading line: `confidence: confident (best score
0.6191; confident threshold 0.39; weak threshold 0.34; 42 candidates; basis
corpus_calibrated_confidence_floor)`.

| Verdict | Meaning |
|---------|---------|
| `confident` | Best score `>= 0.39`. The answer is trusted. |
| `weak` | Best score in `[0.34, 0.39)`. A candidate lead the caller must treat as unverified. |
| `abstain` | Best score `< 0.34`. No trustworthy signal; the rows are low-confidence leads only. |

| Field | Meaning |
|-------|---------|
| `verdict` | One of `confident` / `weak` / `abstain`. |
| `best_score` | Highest score among the ranked candidates — the verdict's input. |
| `total_candidates` | Full scoped candidate count **before** `--limit` truncation. |
| `confident_threshold` | The bar for `confident` (`0.39`). |
| `weak_threshold` | The floor for `weak` (`0.34`); below is `abstain`. |
| `selection_basis` | `"corpus_calibrated_confidence_floor"` — how the thresholds were set. |

**Rows are never dropped for low confidence.** A below-threshold non-empty
answer returns its rows — each flagged per-row as `weak` — under an explicit
`weak`/`abstain` verdict, instead of the old behavior of suppressing them.
An empty result (no semantic index, or the scope matched zero records) is
still a clean no-match exiting `2`; that is distinct from `abstain`, which
means "candidates exist but none is trustworthy".

Every JSON row also carries three per-row confidence fields:

| Field | Meaning |
|-------|---------|
| `score` | Raw cosine similarity (0.0–1.0). |
| `confidence_band` | `"strong"` if `score >= 0.39`, else `"weak"`. A pure deterministic function of `score`. |
| `selection_threshold` | The calibrated threshold (`0.39`) this row was judged against. |
| `selection_basis` | `"corpus_calibrated_confidence_floor"` — how the threshold was set; mirrors drift's `selection_basis`. |

**Derivation.** The `0.39` bar is the issue #263 selection floor, retained by
the issue #221 recalibration: it sits `0.05` above the `eg eval-semantic`
`--fp-threshold` default (`0.34`) — the cosine score at which the offline eval
starts counting an ambiguous-query retrieval as a false positive — giving a
conservative margin over `corpus/semantic_relevance_corpus.json`'s 5 ambiguous
queries (`q026`, `q027`, `q029`, `q031`, `q032`), which define the "no confident
match" case. The `0.34` weak floor is that same eval default: below it there is
not even a candidate signal; between the two bars is a candidate the answer
refuses to trust. The issue #221 acceptance gate measures both bars against
the corpus — ≥90% of the 20 unanswerable queries (the 5 ambiguous plus the 15
held-out queries in `corpus/semantic_confidence_unanswerable.json`) must land
in `abstain`|`weak`, and ≥85% of the 27 answerable corpus queries must land in
`confident`. The fixed-methodology re-run (2026-09-23, full-repo graph, 15,098
File/Symbol candidates) confirms the bars: 24/27 answerable (88.9%)
`confident`, 19/20 unanswerable (95.0%) `weak`|`abstain` — superseding the
flawed 2026-09-22 run, which embedded every node with non-empty text (4,501
nodes, including `Diagnostics`/`PanicRiskSites` nodes that are never retrieval
candidates) and omitted `src/cli/mod.rs`. The procedure and the measured run
live in `calibration/README.md`, `calibration/calibrate.py`, and
`calibration/py_calibrate_fixed.py` (the fixed-population script). The values
are pinned by `corpus/semantic_confidence_fixture.json` (see its
`derivation` note) and verified by integration tests; they cannot drift
silently.

The verdict is deterministic: repeated identical queries produce
byte-identical verdict objects after canonical ordering (score descending,
record ID ascending).

---

## eg query at

Resolve a `file:line` location — a compiler diagnostic (`src/daemon.rs:412`),
a panic backtrace frame, a PR diff hunk, or `git blame -L` output — to the
**smallest enclosing `Symbol` node** whose recorded span contains that line
(issue #151). Purely a span-containment lookup over already-stored
`SourceSpan` data: no daemon, no embeddings, no `--embed` store required.
Strictly read-only: a `--data-dir` embedded store is read through a throwaway
temporary copy (opening the live engine re-persists its index files), so the
original store stays byte-for-byte untouched.

```text
eg query at <PATH>:<LINE> --graph <PATH>   [--at <COMMIT>] [--repo <SELECTOR>]
eg query at <PATH>:<LINE> --data-dir <DIR> [--at <COMMIT>] [--repo <SELECTOR>]
```

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `<PATH>:<LINE>` | yes | Repo-relative path and 1-based line, e.g. `src/lib.rs:42`. The line is taken after the **last** `:`. |
| `--graph <PATH>` | one of | Graph JSONL produced by `eg scan` or `eg scan-history`. |
| `--data-dir <DIR>` | one of | Embedded `AletheiaDB` store. Structural records only — the store does **not** need `--embed`. |
| `--at <COMMIT>` | no | Temporal pin: resolve the location against symbol spans **as they existed at this commit** (full SHA or unique prefix). Requires a history-bearing store. |
| `--repo <SELECTOR>` | no | Restrict resolution to one repository (see [Repository scope](#repository-scope---repo-issue-67)). |
| `--format` | no | Accepted for CLI-surface consistency; the envelope is JSON. |

### Resolution semantics

- **Innermost wins.** When nested symbols contain the line (a method inside an
  `impl` inside a module), the primary `symbol` is the one with the narrowest
  containing span (line width, then byte width, then record ID — all
  ascending). The full enclosing chain of containing `Module` and `Symbol`
  nodes is also reported, ordered **outermost → innermost**; the chain's
  innermost entry is the primary `symbol` whenever the innermost containing
  node is a `Symbol` (a `Module` nested inside a function body can be the
  innermost entry while the primary answer is the enclosing `Symbol`).
- **Absence is the answer.** A line outside every symbol span (blank line,
  file-level `use`/attribute, inter-item whitespace — even inside a module)
  yields the typed `no_enclosing_symbol` error, never a nearest-neighbor
  guess.
- **Current state by default.** Without `--at`, tombstoned records are
  excluded, and a history graph is anchored to its stamped HEAD snapshot
  (issue #82): a path deleted or renamed at HEAD is a `no_match`, never a
  stale pre-deletion symbol. Legacy stores without a stamped snapshot fall
  back to each stable ID's newest recorded version (by valid time,
  independent of record emission order). With `--at`, only records observed
  at that commit participate, so the same line can resolve to different
  symbols (or to none) at different commits.
- **Repository boundary stays explicit.** An unscoped location whose path
  exists in more than one repository fails closed with the
  `ambiguous_repository` stderr diagnostic (exit `1`); re-run with `--repo`.

### JSON output fields

A single deterministic JSON envelope on stdout, byte-identical across runs
for identical inputs and store state:

| Field | Type | Always present | Description |
|-------|------|----------------|-------------|
| `ok` | boolean | yes | `true` on success. |
| `path` | string | yes | Queried repo-relative path, echoed back. |
| `line` | number | yes | Queried 1-based line, echoed back. |
| `symbol` | object | yes | The smallest enclosing `Symbol` node. |
| `enclosing_chain` | array | yes | Containing `Module`/`Symbol` nodes, outermost → innermost. The innermost entry is the primary `symbol` whenever it is a `Symbol`; a `Module` nested inside a function body can be the innermost entry while the primary answer is the enclosing `Symbol`. |
| `repository_id` | string | when attributable | Stable `Repository` record ID owning the answer. |
| `repository` | string | when attributable | Human-usable repository identity handle. |

`symbol` and each `enclosing_chain` entry carry: `record_id`,
`kind` (`"Symbol"` or `"Module"` for chain entries), `schema_version`, `name`,
`symbol_kind` (e.g. `function` / `method` / `struct` / `impl`; absent on
modules), `repo_relative_path`, `span` (`start_byte`, `end_byte`,
`start_line`, `end_line`), and — when recorded — `language`, `visibility`,
`signature`, `git_commit` (history-backed records), and `valid_time`.

### Exit codes and error envelopes

Errors are one-line `{"ok":false,"error":{...}}` envelopes on stdout:

| Code | Error `code` | Meaning |
|------|--------------|---------|
| `0` | — | An enclosing symbol was found and printed. |
| `1` | `malformed_location` | Input is not `<path>:<line>` with a positive 1-based line. |
| `1` | `ambiguous_commit_prefix` | `--at` prefix matches more than one commit; `candidates` lists them. |
| `1` | `ambiguous_repository` / `unknown_repository_selector` / `ambiguous_repository_selector` | Repository selection failed (stderr diagnostic, as elsewhere). |
| `2` | `no_match` | No record carries the path in the selected view (unknown file, or file absent at `--at <COMMIT>`). |
| `2` | `missing_commit` | `--at` commit is absent from the store's history. |
| `2` | `no_enclosing_symbol` | The path is known but no symbol span contains the line. Carries `file_record_id` when the `File` node resolved. |

### Example

```sh
eg scan . --out g.jsonl
eg query at src/lib.rs:412 --graph g.jsonl
```

```json
{
  "ok": true,
  "path": "src/lib.rs",
  "line": 412,
  "symbol": {
    "record_id": "codegraph:v4:abc...",
    "kind": "Symbol",
    "schema_version": 4,
    "name": "outer::Gadget::method_one",
    "symbol_kind": "method",
    "repo_relative_path": "src/lib.rs",
    "span": {"start_byte": 4096, "end_byte": 5200, "start_line": 409, "end_line": 431},
    "language": "rust",
    "visibility": "public",
    "signature": "pub fn method_one(&self) -> usize"
  },
  "enclosing_chain": [
    {"record_id": "codegraph:v4:m01...", "kind": "Module", "schema_version": 4, "name": "outer", "repo_relative_path": "src/lib.rs", "span": {"start_byte": 100, "end_byte": 6000, "start_line": 3, "end_line": 480}, "language": "rust"},
    {"record_id": "codegraph:v4:i01...", "kind": "Symbol", "schema_version": 4, "name": "outer::impl Gadget", "symbol_kind": "impl", "repo_relative_path": "src/lib.rs", "span": {"start_byte": 3900, "end_byte": 5300, "start_line": 405, "end_line": 433}, "language": "rust"},
    {"record_id": "codegraph:v4:abc...", "kind": "Symbol", "schema_version": 4, "name": "outer::Gadget::method_one", "symbol_kind": "method", "repo_relative_path": "src/lib.rs", "span": {"start_byte": 4096, "end_byte": 5200, "start_line": 409, "end_line": 431}, "language": "rust"}
  ]
}
```

The returned `record_id` is a stable handle: feed it directly to
`eg query change-impact`, `eg query failures`, or `eg query context` to pivot
from a raw location into callers, prior failures, and evidence without ever
scanning the file's full symbol list.

---

## eg query locate

Positional entry into the `eg query context` contract (issue #212). Where
`eg query at` returns only the enclosing symbol handle, `eg query locate`
resolves the innermost symbol at a `file:line` **and** returns that symbol's
same trust-separated cross-domain bundle as `eg query context` — source facts,
agent observations, project state, artifacts, and verification evidence — in one
call. An agent holding a stack-trace frame, `git blame` line, diff hunk, or
compiler diagnostic gets the evidence graph without first guessing a symbol
name to enter it.

The span-containment resolution is identical to `eg query at` (it reuses the
same resolver): innermost-of-nested selection, the outermost → innermost
enclosing chain, current-state-by-default view with HEAD-snapshot anchoring,
and the no-guess discipline for lines outside every span. Strictly read-only:
a `--data-dir` embedded store is read through a throwaway temporary copy, so the
original store stays byte-for-byte untouched. Rust extraction only.

```text
eg query locate <PATH>:<LINE> --graph <PATH>   [--at <COMMIT> | --as-of <INSTANT>] [--repo <SELECTOR>] [--supersession <MODE>] [--format json|text]
eg query locate <PATH>:<LINE> --data-dir <DIR> [--at <COMMIT> | --as-of <INSTANT>] [--repo <SELECTOR>] [--supersession <MODE>] [--format json|text] [--daemon]
```

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `<PATH>:<LINE>` | yes | Repo-relative path and 1-based line, e.g. `src/lib.rs:42`. The line is taken after the **last** `:`. |
| `--graph <PATH>` | one of | Graph JSONL produced by `eg scan` or `eg scan-history`. |
| `--data-dir <DIR>` | one of | Embedded `AletheiaDB` store. Structural records only — no `--embed` required. |
| `--daemon` | no | Route the query through the running daemon for `--data-dir` (requires `--data-dir`, conflicts with `--graph`). The daemon `locate` verb returns the same full envelope; typed positional errors keep their codes and the cold path's exit codes. |
| `--at <COMMIT>` | no | Temporal pin: resolve the position against symbol spans **as they existed at this commit** (full SHA or unique prefix). Requires a history-bearing store. Mutually exclusive with `--as-of`. |
| `--as-of <INSTANT>` | no | Temporal pin: resolve against the most recent commit **at or before** this RFC 3339 instant. Mutually exclusive with `--at`. |
| `--repo <SELECTOR>` | no | Restrict resolution to one repository (see [Repository scope](#repository-scope---repo-issue-67)). |
| `--supersession <MODE>` | no | How superseded/contradicted observations are handled in the bundle: `exclude` (default) or `include-but-flag`, matching `eg query context`. |
| `--format` | no | `json` (default) or `text`. |

### The context bundle

On a successful locate, the envelope carries the located `symbol` and
`enclosing_chain` (identical shape and fields to `eg query at`) **plus** the
five trust-separated sections of `eg query context`, anchored on the located
record ID so only the located symbol (not every same-named symbol) drives the
answer:

| Section | Trust class | Contents |
|---------|-------------|----------|
| `source_facts` | deterministic | The located `Symbol`/`File` code-graph nodes. |
| `topology_edges` | deterministic | Structural edges (`DEFINES`, etc.) among the source facts. |
| `observations` | agent-authored | `Observation`/`Decision`/`Failure` nodes citing the symbol. |
| `project_state` | project | Linked `Task`/`AcceptanceCriterion`/issue/PR nodes. |
| `artifacts` | artifact | Linked `Artifact`/`PatchArtifact`/`FileEdit` nodes. |
| `verification_evidence` | verification | Linked `Verification`/`TestRun`/`CommandRun` evidence. |
| `unresolved` | diagnostic | Evidence-link targets absent from this store slice. |

The bundle is **not** temporally filtered under a commit pin: the pin selects
*which* symbol is located, and the bundle is everything known about that symbol
identity — consistent with `eg query context`, which has no temporal selector.

### Resolution semantics

Same as [`eg query at`](#eg-query-at): innermost wins, the enclosing chain is
reported outermost → innermost, current state is the default view, and an
unscoped cross-repository path collision fails closed. Two absence answers are
distinguished:

- `no_enclosing_symbol` — the line sits in a gap inside the file (blank line,
  file-level `use`, comment, inter-item whitespace, or trailing lines after
  the last symbol).
- `line_out_of_range` — the line is **beyond the file's actual last line**.
  The `File` node carries a whole-file span recording the file's true line
  count (`str::lines` semantics: a trailing newline adds no extra line), so
  `max_known_line` cites that count. Graphs whose `File` nodes predate
  whole-file spans carry no `File` span and fall back to the last recorded
  structural span, as before. Both are typed answers carrying the resolved
  `file_record_id`; a nearest-neighbor symbol is never returned.

### Exit codes and error envelopes

Errors are one-line `{"ok":false,"error":{...}}` envelopes on stdout (repository
**selector** rejections print to stderr, as elsewhere):

| Code | Error `code` | Meaning |
|------|--------------|---------|
| `0` | — | An enclosing symbol was found; the symbol, chain, and context bundle were printed. |
| `1` | `malformed_location` | Input is not `<path>:<line>` with a positive 1-based line. |
| `1` | `malformed_timestamp` | `--as-of` is not a valid RFC 3339 instant. |
| `1` | `ambiguous_commit_prefix` | `--at` prefix matches more than one commit; `candidates` lists them. |
| `1` | `ambiguous_repository` | Unscoped path exists in more than one repository; re-run with `--repo`. |
| `1` | `unknown_repository_selector` / `ambiguous_repository_selector` | `--repo` selector failed (stderr diagnostic). |
| `2` | `no_match` | No record carries the path in the selected view (unknown file, or file absent at the pinned point). |
| `2` | `missing_commit` | `--at` commit is absent from the store's history. |
| `2` | `no_commit_at_or_before` | No commit exists at or before the `--as-of` instant. |
| `2` | `no_enclosing_symbol` | The path is known but no symbol span contains the line. Carries `file_record_id`. |
| `2` | `line_out_of_range` | The line is beyond the file's actual last line. Carries `max_known_line` (the file's true line count, or the last recorded structural span for graphs predating whole-file `File` spans) and `file_record_id`. |

### Example

```sh
eg scan . --out g.jsonl
eg query locate src/lib.rs:412 --graph g.jsonl
```

```json
{
  "ok": true,
  "path": "src/lib.rs",
  "line": 412,
  "symbol": {
    "record_id": "codegraph:v4:abc...",
    "kind": "Symbol",
    "name": "outer::Gadget::method_one",
    "symbol_kind": "method",
    "repo_relative_path": "src/lib.rs",
    "span": {"start_byte": 4096, "end_byte": 5200, "start_line": 409, "end_line": 431}
  },
  "enclosing_chain": [ /* module → impl → method, outermost → innermost */ ],
  "source_facts": [ {"record_id": "codegraph:v4:abc...", "kind": "Symbol", "name": "outer::Gadget::method_one", "repo_relative_path": "src/lib.rs"} ],
  "observations": [ {"record_id": "agent_memory:v1:...", "text_summary": "method_one panics on empty input"} ],
  "project_state": [],
  "artifacts": [],
  "verification_evidence": [],
  "unresolved": []
}
```

`locate` is the one-call form of `eg query at` followed by
`eg query context <name>` — but it never needs the intermediate name guess, and
it anchors on the exact located record, so same-name symbols never bleed in.

> **Note.** An MCP-tool wrapper for `locate` is tracked separately (the issue
> #181/#182 tool-surface cluster) and can follow once the CLI contract is
> stable, mirroring how `eg query at` deferred its MCP exposure.

---

## eg query implementors

List the recorded implementors of a locally-defined trait by walking the
inbound `IMPLEMENTS` edges of the resolved trait symbol (issue #133).

```text
eg query implementors <TRAIT> --graph <PATH> [--at <COMMIT>] [--as-of <INSTANT>] [--repo <SELECTOR>] [--format json|text]
```

Strictly read-only and deterministic: no records, indexes, or runtime files
are created, modified, or deleted, and an identical query against an
unchanged source produces byte-identical rows, ordering, and handles across
runs (rows are sorted by `trait_record_id`, then impl `record_id`, then
`edge_record_id`). Because opening the embedded engine re-persists its index
files, the `--data-dir` path reads a throwaway copy of the store; the live
store stays byte-for-byte untouched. Both handle forms — trait name and
canonical record ID — work with and without the temporal selectors.
Without `--at`/`--as-of`, a `scan-history` graph or store is read at its
stamped HEAD: an impl or trait deleted before HEAD is gone (a deleted trait
answers `stale_handle`, exit `2`), matching a plain `eg scan` of HEAD and the
`status: deleted` marker of `eg query symbol`. History replay writes no
tombstone for such a deletion, so the lane checks each record's HEAD snapshot
rather than tombstones alone. `--at`/`--as-of` still answer the set at that
point in history.
Implementing-type resolution never crosses the repository boundary: a
same-named type in another repository is never cited, and the row falls back
to `parsed_only` instead.

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `<TRAIT>` | yes | Exact trait symbol name (qualified when module-nested, e.g. `mymod::Renderable`) or the trait's canonical Symbol record ID. |
| `--graph <PATH>` | one of | Graph JSONL produced by `eg scan` or `eg scan-history`. |
| `--data-dir <DIR>` | one of | Embedded `AletheiaDB` store populated by `eg ingest --adapter embedded`. |
| `--at <COMMIT>` | no | Return the implementor set at this commit SHA or unique prefix (valid-time axis keyed by commit). Exit `1` on an ambiguous prefix. Requires a history graph. Mutually exclusive with `--as-of`. |
| `--as-of <INSTANT>` | no | Return the implementor set at the most recent record at or before this RFC 3339 instant. Mutually exclusive with `--at`. Same temporal-selector contract as `eg query symbol`. |
| `--repo <SELECTOR>` | no | Restrict resolution to one repository (see [Repository scope](#repository-scope---repo-issue-67)). |
| `--format` | no | `json` (default, newline-delimited) or `text`. |

### Completeness contract (`local_traits_only`)

The extractor records an `IMPLEMENTS` edge for a trait whose definition is
resolvable **anywhere in the scanned repository**. As of issue #344 this
includes **cross-file out-of-line trait impls**: the common module layout where
`src/lib.rs` defines `trait T` and a separate `mod m;` file (`src/m.rs`) holds
`impl crate::T for Foo` now edge-backs. A repo-wide index of every trait/type
definition is built after per-file extraction, and each impl the per-file pass
could not resolve locally is retried against it with the same
`crate::`/`self::`/`super::` and module-scope-walk semantics as same-file
resolution (an unqualified `impl Draw for Button` in `m.rs` walks outward to a
crate-root `Draw`; an absolute `impl crate::T for Foo` resolves from the crate
root). Local resolution still wins, so an edge is never emitted twice, and the
pass recomputes from cached per-file facts each scan, so editing either side
re-derives (or retires) the edge.

`impl Display for Foo` (an external/std trait) still produces **no** edge: an
unresolved or ambiguous trait path is left edge-free rather than diagnosed,
because a cross-crate trait is external by construction — this is exactly what
`local_traits_only` means. Generic trait impl headers **are** trait-edge-backed
as of issue #343 (a generic-binder impl `impl<T> Trait for Type<T>` and a
generic-trait instantiation `impl Trait<Args> for Type` both resolve their
trait), and this now applies cross-file too. Two forms stay deliberately
bounded out: an **inherent** generic impl (`impl<T> Type<T>`, no `for` clause)
keeps its self-referential record edge and is never a trait implementor, and a
**blanket** impl (`impl<T> Trait for T`, whose `for` target is a bare binder
type parameter) mints no edge at all — it covers every type and has no single
implementing-type record. A **negative** impl (`impl !Trait for Foo`, e.g.
`impl !Send for Foo`) also mints **no** edge: it asserts that the type
explicitly does *not* implement the trait, so it never edge-backs and never
surfaces `Foo` as an implementor of `Trait`. The remaining honest bounds:
**cross-crate** traits (std/deps), **non-Rust** languages, blanket impls, and a
`use`-alias of a trait in a **non-root** module that the scope walk cannot see
stay unresolved. A bare (unqualified) name whose **simple name is
ambiguous** across the same-file or repo impl-target definitions and that carries
**no** captured `use` import naming it (see import-aware resolution below, issue
#393) is left unresolved: it may be a `use`-alias of a non-root definition, so
rather than guess a root binding a missing edge is preferred over a wrong-target
one. This same-name ambiguity
bound applies on **both** resolution paths, sharing one counting predicate so
they cannot diverge: the **local/inline-module** per-file resolver (a bare name
that a same-file scope walk resolves only by reaching **outward** to a
same-named root/outer definition — e.g. `mod m { use crate::a::T; impl<U> T for
Foo<U> {} }` beside a root `trait T` — is left unresolved rather than mis-bound
to the root), and the repo-wide **cross-file** pass (an out-of-line impl whose
bare trait/type name is ambiguous across the repo index). A bare name that
resolves in the impl's **own** module is trusted verbatim and never suppressed.
The ambiguity bound covers **all impl-target kinds**
(traits **and** type-defining targets: `struct` / `enum` / `type_alias`), not
just traits, because a non-generic inherent impl (`impl Foo {}`) carries the
**type** name `Foo` as its bare reference and the scope walk resolves bare names
against every one of those kinds. So a bare name shared across crate/module
scopes by any impl-target kind — a root `T` and a non-root `a::T` (traits), or a
root `struct Foo` and a `use`-aliased `a::Foo` behind `impl Foo {}` (types) — is
left unresolved rather than mis-targeted. The accepted trade-off: when a trait
`T` and an unrelated type `T` coexist across files, a bare `impl T for X` that
once resolved is now left unresolved — a rare potential wrong-edge converted into
a rare missed-edge, the honest-bound direction consistent with
`local_traits_only`.

**Import-aware bare-name resolution (issue #393).** The same-name ambiguity
rule above only sees definitions the impl-target index *already knows*. An
external or std trait brought in by a `use` — `use std::fmt::Display;` — is not
in that index, so an ambiguity count of one would let the scope walk mis-bind a
bare `impl Display for Foo` to a same-named **local** `trait Display`. Rather than
leave every such bare name unresolved, the extractor captures the resolved import
**path** each **module-item** `use` binds (a direct `use` item of the impl's own
module, *not* one nested inside a function body or block), and the cross-file
resolver binds a bare (unqualified) trait/type name to the target that import
**names** — `use crate::a::T; impl T for Foo` edge-backs `Foo` to `a::T` (not a
root `T`), `use crate::a::T as U; impl U for Bar` binds through the rename, and a
grouped `use crate::a::{T};` distributes the group prefix. Import-aware in-repo
resolution decides whether an import can name a local target by its **first
`::`-separated segment**, not by requiring an explicit root prefix (Codex
"crate-root local imports" on PR #399). An import path is resolved in-repo when it
is either **in-repo-rooted** — first segment `crate`, `self`, `super`, or `Self` —
**or** its first segment is **not** a known **extern-prelude crate name**. The
extern-prelude exclusion set is closed: `std`, `core`, `alloc`, `proc_macro`,
`test`. This splits bare first-segment imports two ways per Rust 2018+ path
resolution:

- `use std::fmt::Display;` / `use core::fmt::Debug;` — first segment is an
  extern-prelude crate, so the path names an **external crate** and resolves to
  **no** in-repo definition, minting **no** edge even when the repo
  *coincidentally* defines a same-path local module (e.g. `mod std { mod fmt {
  trait Display {} } }`). Without this exclusion the captured extern path would run
  through the in-repo scope walk and steal the coincident local trait — a
  wrong-target edge (the round-1 behaviour, preserved).
- `use a::T;` — first segment `a` is **not** an extern-prelude crate, so it names a
  **local crate-root module** (valid Rust 2018) and edge-backs `impl T for Foo` to
  the local `a::T`, exactly as `use crate::a::T;` does. Recovering these bare
  crate-root-local imports fixes the round-1 recall regression that dropped every
  bare (non-`crate::`-prefixed) root-local import.

Resolution still requires an actual in-repo target to exist, so an ordinary
external dependency (`use serde::Serialize;`) mints **no** edge simply because no
local `serde::Serialize` matches — **no dependency list is consulted**. Resolvable
paths are matched against the crate-root-partitioned index: an in-repo-rooted path
is normalized (`crate::`/`self::`/`super::` stripping, exactly as a qualified impl
trait path), and a bare crate-root-local path (`a::T`, no prefix to strip) is
looked up as a crate-root-relative qualified name in the impl's own crate root — so
the recall recovery never reintroduces a wrong-target edge. **Accepted rare
bound:** a local module whose name collides with a declared dependency crate (e.g.
a hand-rolled `mod core`) is ambiguous/invalid Rust and is treated as external —
out of scope. Import capture respects Rust's non-inherited
`use` visibility exactly (own module scope only; an ancestor/root, sibling-module,
or **block-local** `use` is never captured for the impl's scope), so a bare name
recovered here can only bind what a co-located `use` truly imports. A bare name
resolvable in the impl's **own** module still wins at depth 0 before any import
handling. Three bare-name cases stay bounded out. A **glob** import (`use a::*;`)
binds no specific segment, so the bare `impl T for Foo` beside it is genuinely
un-imported and — when its simple name is ambiguous across the crate root's
impl-target definitions — is left **unresolved** (the honest missing-edge
direction).

The import lookup is **tri-state** (Codex round-5 finding P2, PR #399), and the
three states are what keep a shadowed name from leaking into the scope walk:

- **Resolved** — exactly one `use` import binds the name to a resolvable in-repo
  path (in-repo-rooted, or a bare non-extern-prelude first segment). The path is
  matched against the crate-root-partitioned index; a match mints the edge, an
  index miss mints **no** edge — and in neither case does it fall through to the
  scope walk.
- **Veto** — a `use` import binds the name but it resolves **externally** (a single
  extern-prelude path such as `use std::fmt::Display;`) or **ambiguously** (2+
  distinct cfg-gated paths). The import *shadows* the bare name, so the resolver
  mints **no** edge **and suppresses the scope-walk fall-through**. This is the fix
  for the round-4 regression where a vetoed binding silently fell through and let
  the scope walk mis-bind a coincidental **root-local same-name trait** (e.g. a
  root `trait Display` reached at depth 0) — a wrong-target edge in the
  configuration where the name is actually the external `std::fmt::Display`. A
  single external import shadows the local name exactly as an ambiguous one does.
- **NoImport** — no `use` import binds the name at all; the resolver falls through
  to the scope walk and the conservative same-name ambiguity bound above (normal
  #389 recall for same/parent-module traits). Only an actual `use`-binding of the
  name triggers a Veto — a bare `impl T for X` with **no** `use` importing `T`
  still resolves outward via the scope walk.

A **cfg-gated same-name collision** — the same simple name bound to two *distinct*
paths in one module scope, `#[cfg(feature = "std")] use std::fmt::Display;`
alongside `#[cfg(not(feature = "std"))] use crate::local::Display;` (or
`use crate::Display;` for a root-local trait) — is the ambiguous Veto case: the
extractor keeps *both* import facts (it does not last-wins collapse them), and
because one name resolves to two distinct paths the resolver mints **no** edge and
does **not** scope-walk (Codex round-4 finding E and round-5 finding P2, PR #399).
Collapsing the two to the in-repo path would have minted a local edge even in the
configuration where the name is the external std trait; vetoing both is the
conservative shadow-veto outcome. One name resolving to one distinct path (the same
path repeated is not ambiguity) still resolves. The
incremental-cache schema version is **13** for the serde-default
`use_trait_imports` per-file facts this capture records (alongside the crate-root
partitioning below); the finding-E fix keeps the same fact *shape* (it changes only
how many facts a colliding name emits), and the round-5 tri-state veto is a pure
in-memory resolution change that records **no** new fact, so the schema version
stays **13** — no further bump is required and older caches rebuild.

**Multi-crate-root packages are partitioned by crate root (issue #394).**
The repo-wide index keys on `(crate_root, crate-root-relative qualified name)`, so
when a package has more than one crate root a root `trait T` in each is a
**distinct** index entry. Auxiliary buildable targets each form their own crate
root — `src/bin/<name>.rs` / `src/bin/<name>/**` (`bin:<name>`), `examples/**`
(`example:<name>`), `tests/**` (`test:<name>`), `benches/**` (`bench:<name>`), and
`build.rs` — while `src/lib.rs`, `src/main.rs`, and their module files share the
primary crate root. A pending impl's candidates are restricted to its **own**
crate root, so a library `impl crate::T for Foo` now correctly edge-backs to the
**library** `T` even when a binary crate root also defines a root `T`, and the
binary's `impl crate::T for Bar` binds the **binary** `T` — the two never
cross-pool. One documented residual bound: a package carrying **both** `src/lib.rs`
and `src/main.rs`, each defining a same-named **root** trait, still pools those two
in the shared primary root (a single file's path cannot distinguish the library
crate from the default binary crate); the common auxiliary-target case is fully
partitioned.

**Test / example / bench HELPER modules are assigned to the entry crate that
`mod`-includes them.** Path classification alone would stamp a shared helper like
`tests/common/mod.rs` into its own synthetic crate root `test:common`, even though
it actually compiles as a module of the entry crate `tests/it.rs` (`test:it`) that
declares `mod common;`. Because a pending impl's candidates are restricted to its
own crate root, an `impl crate::T for Foo` in that helper would otherwise miss a
trait `T` defined in the entry file. The cross-file pass therefore consults the
`mod` inclusion graph: each entry crate root (`tests/<name>.rs`,
`examples/<name>.rs`, `benches/<name>.rs`, and their `<name>/main.rs` directory
forms) is walked down its transitive plain `mod <name>;` declarations, and a
helper reachable from **exactly one** entry crate is reassigned to that entry's
crate root — so the helper's impls resolve against the entry's traits.
Conservatively, a helper reachable from **two or more** distinct entry crates (a
genuinely shared `mod common;` included by several test binaries), or a file cargo
also compiles as its **own** aux target (`tests/common.rs`), keeps its path-based
crate root and stays **unresolved** — a missing edge, never a wrong one. Only
test/example/bench helper files are subject to this reassignment; `lib`/`bin`/
`build` assignment is unchanged. Residual bound: only the crate-root partition key
is remapped (not a helper symbol's qualified name), so a deeply nested helper
defining a root-level symbol that collides by simple name with the entry crate's
own root symbol can become same-name-ambiguous and stay conservatively
unresolved.

The query surfaces these bounds instead of hiding them:

- Every implementor row and every zero-implementors signal carries
  `completeness: "local_traits_only"`.
- A trait that resolves to a live record but has zero recorded `IMPLEMENTS`
  edges emits an explicit `zero_implementors_recorded` signal row (exit `0`)
  with a `note` explaining the bound — never a bare empty answer presented as
  authoritative.
- A name that resolves to **no** live record (typical for external/std
  traits, which have no local Symbol record at all) is a `no_match` (exit
  `2`), with the same explanation in `error.message`.

Absence of a row is therefore never proof that no implementation exists.

### Ambiguity rule

A trait name that resolves to multiple distinct live symbols (same name in
different modules/files) returns the implementors of **every** candidate,
each row labeled by its `trait_record_id` and `trait_name`; a candidate is
never picked implicitly. Ordering is deterministic (candidates by record ID).
This holds across repositories too: the unscoped current view is a list
query per the [repository-scope contract](#when-repository-scope-is-required)
— colliding same-named traits from different repositories are returned side
by side, each row carrying its own `repository_id`/`repository`, never
merged; use `--repo` to narrow. Only the single-answer temporal views fail
closed on an unscoped multi-repository collision.
Pass the qualified name or the trait's record ID to narrow to one candidate.
Name resolution considers only symbols whose kind can be an `IMPLEMENTS`
target (trait, class, interface, struct/enum/union, type aliases; legacy
records without a recorded kind are included): a `fn` sharing a trait's name
lives in a different namespace and never adds a spurious zero signal. A name
resolving only to non-target kinds is a `no_match` whose `error` names the
kinds (`non_target_symbol_kinds`); an explicit record-ID handle always
answers for exactly that record.
The rule is uniform across time views: `--at` and `--as-of` also return
every same-named candidate at the pinned point (per candidate, the newest
record at or before the instant), labeled the same way. An unscoped
multi-repository collision fails closed with the `ambiguous_repository`
diagnostic.

Scan-history stores replay full per-commit snapshots and emit no tombstone
when a symbol or relationship disappears (removal is visible as absence from
later snapshots). Consistent with the sibling verbs (`eg query symbol` lists
every snapshot version; `transitive-callers` walks deduplicated history
edges), an **unpinned** query over such a store answers with the union
across recorded history — every row labeled with its provenance
`git_commit`, never silently frontier-trimmed. Pin `--at <tip>` for the
frontier/current answer; current-tree stores (`eg scan` / incremental)
carry real tombstones and are frontier-accurate unpinned. `--as-of` is
timestamp-based at parity with `eg query symbol --as-of`: a trait that
stopped appearing without a tombstone resolves at its newest snapshot at or
before the instant, and the implementor rows are pinned to — and labeled
with — that snapshot's commit. When two commits share one committer
timestamp, the tie resolves from stored facts, independent of store read
order: the tied commit that no other tied candidate records as a parent
wins (recorded parent links recover chains); between unrelated equal-time
commits — where true topological order is not recoverable from stored
facts — the largest commit SHA wins as a documented deterministic
fallback.

Over an embedded store (`--data-dir`), a temporal selector reads the
history-inclusive store view (through the same throwaway read-only copy).
The embedded store keeps every per-commit node snapshot but only the latest
physical version of each edge, so a pinned view additionally accepts an
`IMPLEMENTS` edge whose source is an `impl`-block symbol with a snapshot at
the pinned commit — sound because the impl block's identity encodes the
implemented trait. Type-source edges (Python/TS classes, Go embedding) get
no such fallback: heritage can change without the class identity changing,
and a fabricated pinned relationship would be a guess.

### Exit codes

| Code | Meaning |
|------|---------|
| `0` | Implementor rows returned, or the trait resolved with zero recorded implementors (explicit `zero_implementors_recorded` signal row). |
| `1` | Invalid selector: malformed `--as-of` timestamp, ambiguous `--at` commit prefix, unknown/ambiguous repository selector, or ambiguous unscoped repository collision. Message on stderr. |
| `2` | The trait could not be resolved. Stdout carries `{"ok":false,"error":{"code":"no_match",...}}`, or `{"ok":false,"error":{"code":"stale_handle",...}}` when the handle resolves only to tombstoned record(s), or `{"ok":false,"error":{"code":"no_commit_anchor",...}}` when a temporal selector resolves a snapshot without a commit anchor (current-tree/refresh records) — a pinned implementor set requires scan-history commit snapshots, and answering with the unpinned view would leak later changes into the past. |

### JSON output — implementor rows

One JSON object per line (JSONL), one line per recorded implementor.

| Field | Type | Always present | Description |
|-------|------|----------------|-------------|
| `record_id` | string | yes | Stable record ID of the `impl` Symbol — the citable handle for the impl block. |
| `schema_version` | number | yes | Record schema version of the impl Symbol. |
| `kind` | string | yes | Always `"Symbol"`. |
| `symbol_kind` | string | when recorded | Symbol kind of the impl record (typically `"impl"`; absent on legacy graphs without symbol-kind metadata). |
| `name` | string | yes | Impl display name, e.g. `"impl Renderable for Circle"`. |
| `implementing_type` | string | yes | Qualified name of the implementing type, resolved from the impl against the graph's Symbol records when possible. |
| `implementing_type_record_id` | string | when resolved | Stable record ID of the implementing type's Symbol record. |
| `implementing_type_resolution` | string | yes | `"resolved"` when the type maps to a live Symbol record, `"parsed_only"` when only the impl display name could be parsed (e.g. the type is defined outside the store). |
| `trait_record_id` | string | yes | Stable record ID of the resolved trait this row belongs to. |
| `trait_name` | string | yes | Resolved trait's (qualified) name. |
| `repo_relative_path` | string | when recorded | Repo-relative file of the impl block. |
| `span` | object or null | yes | Source span of the impl block (`start_byte`, `end_byte`, `start_line`, `end_line`). |
| `edge_record_id` | string | yes | Stable record ID of the connecting `IMPLEMENTS` edge. |
| `git_commit` | string | history graphs / pinned views | Commit SHA the edge (or impl record) was recorded at. |
| `repository_id` | string | when attributable | Stable `Repository` record ID owning the impl row. |
| `repository` | string | when attributable | Human-usable repository identity handle. |
| `completeness` | string | yes | Always `"local_traits_only"`. |

### JSON output — zero-implementors signal

Emitted (exit `0`) once per resolved trait candidate that has no recorded
`IMPLEMENTS` edge:

| Field | Type | Description |
|-------|------|-------------|
| `ok` | bool | `true` — the trait resolved; the answer is the explicit zero signal. |
| `code` | string | Always `"zero_implementors_recorded"`. |
| `trait_record_id` / `trait_name` | string | The resolved trait's handle. |
| `repo_relative_path` / `span` | string / object | The trait definition's citable handle. |
| `repository_id` / `repository` | string | Owning repository, when attributable. |
| `implementors_recorded` | number | Always `0`. |
| `completeness` | string | Always `"local_traits_only"`. |
| `note` | string | Human-readable statement of the locally-defined-traits-only bound. |

### Example

```sh
eg scan . --out g.jsonl
eg query implementors Renderable --graph g.jsonl
```

```json
{"record_id":"codegraph:v4:1f0a…","schema_version":4,"kind":"Symbol","symbol_kind":"impl","name":"impl Renderable for Circle","implementing_type":"Circle","implementing_type_record_id":"codegraph:v4:77aa…","implementing_type_resolution":"resolved","trait_record_id":"codegraph:v4:0be1…","trait_name":"Renderable","repo_relative_path":"src/shapes.rs","span":{"start_byte":120,"end_byte":420,"start_line":7,"end_line":15},"edge_record_id":"codegraph:v4:9c3d…","completeness":"local_traits_only"}
```

`--format text` prints one human-readable line per row (e.g.
`Circle (impl Renderable for Circle) implements Renderable @ src/shapes.rs:7 (completeness: local_traits_only)`);
the text format is not stable and must not be parsed.

Out of scope for this verb: emitting edges for external/std (cross-crate)
traits, blanket impls (`impl<T> Trait for T`), method-level breakage analysis,
and the outbound direction ("what does this type implement"). Same-file generic
trait impls are in scope as of issue #343; cross-file out-of-line trait impls
are in scope as of issue #344.

## eg query evidence-path

Trace **one deterministic cross-domain evidence witness path between two
records** (issue #247): given two exact record handles, return the shortest
connecting chain over the graph's evidence/provenance edge subgraph — or an
explicit `no_path` verdict. Answers *"is record A grounded in record B, and by
what chain?"* without hand-walking the graph.

```sh
eg query evidence-path <SOURCE_ID> <TARGET_ID> --graph graph.jsonl        # exit 0 on a witness path
eg query evidence-path <SOURCE_ID> <TARGET_ID> --data-dir .egregore       # embedded, read-only
eg query evidence-path <SOURCE_ID> <TARGET_ID> --graph graph.jsonl --format text
```

Only **evidence/provenance** edges are traversed (`OBSERVES`, `HAS_EVIDENCE`,
`VALIDATED_BY`, `PRODUCED_EVIDENCE`, `FRAME_RESOLVES_TO`, `EMITTED_DURING`,
`REFERENCES_TASK`, `CLOSES_ACCEPTANCE_CRITERION`, `OWNED_BY_TASK`, …); code-graph
topology (`CALLS`, `CONTAINS`, `DEFINES`, …) and intra-memory scaffolding
(`SESSION_OF`, `AUTHORED_BY`) are **excluded** by design. The classification is an
exhaustive compile-time partition of every edge label (the completeness
invariant), and both class lists ride in the envelope so a `no_path` verdict is
never presented as proof no grounding exists.

Reachability is **undirected** (a grounding chain mixes edge directions), so each
hop reports the edge's native `from`/`to` plus a `traversal_direction`
(`forward`/`reverse`). The path is the deterministic shortest path: fewest hops,
then the smallest `(neighbor_record_id, edge_record_id)` at each step. Deleted
(tombstoned, non-temporal) records — and edges touching them — are excluded (a
current-state view; no `--at`/`--as-of`). An `EMITTED_DURING` hop additionally
carries its `basis` (`content_hash_join` / `temporal_correlation`) and documented
`confidence` (`1.0` / `0.5`) — a correlation lead, never causation.

Exit codes: `0` on a witness path (≥ 1 hop); `1` on identical endpoints or a
`no_path` verdict between two live endpoints; `2` when an endpoint is absent
(`endpoint_not_found`) or tombstoned (`endpoint_tombstoned`, a distinct label).
The lane is repo-agnostic (endpoints are exact IDs; a chain may cross repos), so
there is no `--repo` flag. Read-only, redaction-safe (only IDs, domains, kinds,
edge labels, paths, spans, counts, and basis strings escape), and byte-identical
across runs. A witness path proves a live evidence-edge chain connects two
records; it is not proof the cited code still matches current source. See
`docs/cli/evidence-path.md`.

## eg query uses

Find **every usage site of an external dependency symbol before upgrade**
(issue #258): given a fully or partially qualified path such as
`tokio::spawn` or `aletheiadb`, return each call site the repo-wide resolver
could *not* bind to an in-repo definition — i.e. each place the dependency
symbol is actually called. Answers *"if I bump this crate, what breaks?"*
without hand-reading every file.

```sh
eg query uses tokio::spawn --graph graph.jsonl                 # exit 0 on ≥ 1 site
eg query uses aletheiadb --data-dir .egregore --format text    # partial path, human-readable
eg query uses tokio::spawn --graph graph.jsonl --repo my-repo  # one repo in a multi-repo store
eg query uses tokio::spawn --data-dir .egregore --at <sha>     # pin a commit
eg query uses tokio::spawn --data-dir .egregore --as-of <ts>   # pin an instant
```

The lane reads two AST-derived relations only: `CALLS` edges whose
`resolution` is `unresolved`, and each file's `IMPORTS` edges. Every written
callee is resolved against the file's `use` declarations, so the lane is
**alias-aware**: `use a::b::c as d; d(...)` reports under `a::b::c`, and a bare
`spawn` imported via `use tokio::spawn;` reports under `tokio::spawn`. Nested
groups and `self` leaves bind too: `use std::{fs::{self, File}, process::Command};`
binds `fs`, `File` and `Command` to their full paths (issue #681).
Matching is **segment-aware**: `aletheiadb` matches `aletheiadb::Store::open`
but `tokio::spaw` never matches `tokio::spawn`. An ambiguous alias (two
imports binding the same name in one file) resolves to nothing — resolution
stays conservative rather than guessing.

Because every row is backed by a parsed call site, **comments and string
literals can never produce rows**: a `// tokio::spawn` comment or a
`"aletheiadb::Store"` string is invisible to this lane by construction.

Each JSON row carries `record_id`, `schema_version`, `repo_relative_path`,
`span` (the first site for that written callee in the file — repeated callers
of the same callee collapse to one row), `callee` (as written), `import_path`
(the alias-resolved path), `external` (the external-vs-internal boolean), and
`trust`. Rows whose path falls inside the repository's own crate namespace
(`crate::…`, or a `use` path rooted at the repo's own crate) are reported with
`external: false` and a `hint` pointing at `eg query transitive-callers` —
a resolved-in-repo symbol's callers are that lane's job, not this one's.
Out of scope by design: resolved internal `CALLS` edges, `UnresolvedDispatch`
trait markers, and `MENTIONS` (no general extractor relation exists under that
label, issue #442).

Exit codes: `0` when at least one usage site is found; `2` for a
well-formed path with zero sites (`no_match`) or a temporal pin against a
graph with no commits (`empty_history`, exactly like `who-constructs`); `1`
for a malformed path (`malformed_path`) or an unsupported corpus/temporal
combination. Supports `--repo`, `--at`, `--as-of`,
`--at-head` / `--all-history` (the issue #427 corpus selectors, mirroring
`who-constructs`), and `--format json|text`. Output is deterministic:
`(repo_relative_path, span start, callee, import_path)`.

**Boring-substitute comparison.** `rg 'tokio::spawn'` finds the text but also
every comment, string literal, and doc mention — and misses every
`use tokio::spawn; … spawn(...)` alias site, which is usually the majority.
rust-analyzer "find references" needs a fully-resolved workspace and gives up
exactly where this lane starts (unresolved external paths). Sourcegraph code
search is text search with the same alias blindness. `cargo outdated` /
`cargo-geiger` tell you a dependency *is* stale, not *where* it is used.
`eg query uses` is the narrow tool for the pre-upgrade question: the complete,
alias-resolved, false-positive-free usage list, as JSON your agent can act on.

## eg query failure-hotspots

Rank **code targets by repeated agent-failure density** (issue #254): the
store-wide complement to `eg query failures`. Where the per-handle lane
answers "did anyone fail HERE?", this lane answers the operator's question
*before* dispatching the next agent — *"which code targets burned the most
agent attempts?"* — with no caller-supplied handle.

```sh
eg query failure-hotspots --graph graph.jsonl                  # exit 0 on ≥ 1 failure record
eg query failure-hotspots --data-dir .egregore --limit 5       # top 5, truncation signaled
eg query failure-hotspots --graph graph.jsonl --since 2026-09-01T00:00:00Z  # last week
```

Every live agent-authored `Failure` record resolves to its code
(`Symbol`/`File`) targets through the failure-link relations, and targets are
ranked by **distinct failing-run count** (`session_id` provenance; a failure
with none counts as its own run), with **total failure count** as the
documented tie-break and `target_record_id` as the final tie-break for
byte-identical rankings across repeated runs. Each row carries a citable
handle — the target `record_id` + `repo_relative_path`/span — and the list of
contributing `Failure` `record_id`s with their run/session handles, so no row
is a bare count with no evidence. Failures that resolve to no code target are
reported in an explicit `unresolved` section (`task_only` / `no_code_target`),
never silently dropped.

Exit codes: `0` when at least one live `Failure` record is in scope; `2` for a
store with zero live failures (`no_match`); `1` for an invalid `--limit` or a
malformed `--as-of`/`--since` instant. `--limit N` caps rows and the header
signals truncation (`truncated`, `total_hotspots` vs `returned_hotspots`).
`--as-of`/`--since` scope the aggregation to failures observed within the
window (undated failures are excluded when a selector is active). Supports
`--format json|text`. Tombstoned failures are excluded entirely.

**Boring-substitute comparison.** The per-handle lanes (`eg query failures`)
require a suspect; `git log -S` / churn hotspots (issue #128) and CodeScene
rank by *source change frequency* — a stable file that silently defeats every
agent shows up in neither. Issue trackers know task status, not
code-target-level agent attempts. Nothing else aggregates per-run failures
into a ranked, evidence-cited map of where agents keep drowning.

## eg query diagnostics

List persisted **extractor-coverage-gap `Diagnostic` graph nodes** (issue
#246): the extractor's self-declared blind spots — where it flagged something
it could not parse or resolve — as citable rows, with no scan or recompute.
Each row carries the stable `record_id`, `repo_relative_path`, the complete
byte/line `span` (which slices the cited source), the diagnostic
`name`/subject, and the human `summary` (e.g. `unsupported macro invocation
println!`).

```sh
eg query diagnostics --graph graph.jsonl                    # all gap markers
eg query diagnostics --graph graph.jsonl --file src/main.rs # one file
eg query diagnostics --data-dir .egregore --repo owner/name # one repository
```

The closed set is `Diagnostic` nodes carrying **both** a repo-relative path
and a span. Source-authored markers (TODO/FIXME `DebtMarker`s,
`.unwrap()`/`.expect()` `PanicRiskSite`s) are different node kinds and can
never match — the lane never reclassifies them. Span-less `Diagnostic` nodes
(skipped-manifest holes) and path-less importer diagnostics are excluded by
construction. Rows are ordered deterministically (`repo_relative_path`,
`span.start_byte`, `git_commit`, `record_id`), so repeated runs over an
unchanged store are byte-identical. Supports `--repo`, `--file`,
`--at-head`/`--all-history` corpus selectors, and `--format json|text`. See
[diagnostics.md](diagnostics.md) for the full field table.

Exit codes: `0` with NDJSON rows when gaps exist; `0` with an explicit
`{"ok":true,"lane":"diagnostics","diagnostics":[],"empty_reason":"no_gaps_in_scope"}`
marker when the scope is clean (a citable positive fact, distinct from error);
`2` when `--file` names nothing in the store (`unknown_file`); `1` for an
unknown/ambiguous `--repo` selector.

"No extraction-gap diagnostics in scope" is not proof the code is fully
understood for any other purpose — only that the extractor flagged nothing it
could not parse.

## eg brief (working-tree-diff-scoped evidence briefing)

`eg brief` is a standalone top-level command (issue #214), not a `query`
subcommand: it computes the uncommitted working-tree diff at `repo_path`,
resolves the changed files and the symbols whose recorded spans intersect the
changed hunks, and returns one trust-separated JSON object with prior failures
(runtime vs agent-authored), source facts, observations, decisions, in-flight
tasks, verification evidence, and drift warnings — plus a `store_coverage` map
and the store-freshness staleness marker. Strictly read-only; a clean working
tree exits `0` with empty but well-formed sections. See [brief.md](brief.md) for
the full contract.

```sh
eg brief [repo_path] (--graph <path> | --data-dir <dir>) [--repo <id>] [--staged-only] [--format json|text]
```
