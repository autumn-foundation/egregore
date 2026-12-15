# eg query hot-paths

List span signatures by p95, error rate or count (ADR
[spans-in-the-index](../adr/spans-in-the-index.md)). It reads the hourly
span rollups that `POST /feed/spans` and `eg import span-rollups` write
(`docs/schema/span-rollup.md`), and names where each span resolves with
the frame ladder of [`resolve-frames`](resolve-frames.md).

> **Rows are runtime observations, never verification.** A span resolves
> when it names a symbol, not when the symbol is slow. A slower p95 between
> two releases is a lead to inspect: load, inputs and the host change too.

## Usage

```text
eg query hot-paths --graph <PATH> | --data-dir <DIR>
    [--repo <SELECTOR>] [--under <PATH-PREFIX>]
    [--hours <N> | --range <BASE>..<HEAD>]
    [--sort p95|error-rate|count] [--limit N] [--format json|text]
```

- `--repo` keeps the spans of one repository. `--under` keeps the spans
  whose code path starts with a prefix.
- `--hours` (default 168, at most 2160) sets the window. The window ends at
  the newest bucket hour in the store, never at the wall clock, so an
  unchanged store answers the same bytes.
- `--range BASE..HEAD` takes two 40-hex revisions. Each signature of HEAD
  stands beside the signature of BASE with the same service and name that
  ran the same symbol. A span that does not resolve to one symbol matches
  by its code location instead. When one symbol ran at several locations,
  every HEAD signature first takes the BASE signature at its own location;
  only then do the HEAD signatures still without one take the BASE
  signatures left, in signature ID order. Each side reads every bucket of
  its signature. The rows order by the change from BASE: the largest p95
  growth, error-rate growth or count growth first. `only_in_base` lists
  the BASE signatures that HEAD no longer has.
- `--sort` (default `p95`). Ties break on the signature ID.
- `--limit` (default 20, at most 200). `total_rows` and `truncated` say
  what the cap cut.

A row carries `signature_id`, `repository_id`, `service`, `name`,
`revision`, the code location (`code_path` and `code_line`, or
`code_function`), `target` (`resolution`, `basis`, `target_record_ids`),
`stats`, and in a range `base` and `base_signature_id`. `stats` and `base`
hold `buckets`, `count`, `errors`, `error_rate` (a four-place decimal
string), `p95_us_at_most` and `max_us`.

`p95_us_at_most` is the upper edge of the merged-histogram bucket that
holds the 95th percentile, so it is within a factor of two of the true
value. Hourly percentiles never merge.

`basis` is `pinned` when the span resolved at its own revision,
`revision_unpinned` when it resolved HEAD-anchored, and `repository_absent`
when the store holds no repository for it.

## Exit codes and typed absence

- `0`: an answer. `diagnostics` holds `no_resolved_spans` when no row
  resolves to a symbol or file, and `no_rows_in_window` when every bucket
  of the scope is older than the window.
- `1`: `invalid_limit`, `invalid_hours` or `malformed_range`.
- `2`: `no_spans` (the scope holds no span bucket) or `unknown_revision`
  (no span of the scope carries a revision of the range).

Each error is one JSON envelope on stdout:
`{"ok":false,"error":{"code":"no_spans"},"message":"..."}`.

## Over MCP

The MCP read tool `hot_paths` (`eg mcp`, `eg serve`) gives the same answer
with `ok: true` and a `freshness` stamp. An error is the stable envelope with
the same codes, plus `invalid_sort`. zerg reads it for the Runtime tab of the
Index page. See `docs/cli/mcp.md`.

## Store

`--data-dir` reads every version of the code beside the span records, so a
pinned span resolves at its revision. A `--graph` needs a `scan-history`
graph for the same effect. Over a current-state graph every span resolves
HEAD-anchored.

## Honest limits

- A span with no code location shows `no_location` and names no symbol.
- A span of a service whose repository the owner did not pick shows
  `repository_absent`.
- The answer is as good as the rollups. zerg templates span names and keeps
  at most three exemplar trace ids per bucket; a raw trace lives in the
  OTLP backend, never in the index.
