# eg query error-owners

Route a **runtime error signature to the people most likely to know the code
its backtrace lands in**. The lane joins two answers Egregore already gives but
never put side by side:

- `eg query error-context` ([error-context.md](error-context.md), issue #324)
  resolves an `ErrorSignature` and the `FRAME_RESOLVES_TO` frames that
  `eg resolve-frames` ([resolve-frames.md](resolve-frames.md), issue #322)
  bound to code;
- `eg query ownership` ([ownership.md](ownership.md), issue #245) turns
  `scan-history` Git authorship into per-file ownership shares.

`error-owners` follows each routable frame to its file, looks that file up in
the ownership map at the repository head, and ranks authors by how much of the
signature's frame mass lands in commits they made.

> **Candidate owners are routing leads for triage, never proof of fault, blame,
> or responsibility.** A resolved frame proves the backtrace *names* a symbol,
> not that the symbol caused the error. Ownership shares are empirical Git
> authorship history, never declared ownership, CODEOWNERS, review authority,
> or expertise.

## Synopsis

```text
eg query error-owners <HANDLE> --graph <PATH>   [--repo <SELECTOR>] [--threshold <PERCENT>] [--limit N] [--format json|text]
eg query error-owners <HANDLE> --data-dir <DIR> [--repo <SELECTOR>] [--threshold <PERCENT>] [--limit N] [--format json|text]
```

`<HANDLE>` resolves exactly as in `error-context`: a `log:v<N>:<hex>`
`ErrorSignature` ID, a unique fingerprint hex prefix, or an exact symbol name
whose frames resolved to it (every signature naming that symbol is routed
together).

## Workflow

```sh
eg scan-history . --out history.graph.jsonl
eg scan-logs app.log --repo-path . --out log.graph.jsonl
eg resolve-frames log.graph.jsonl --graph history.graph.jsonl --out frames.graph.jsonl
cat history.graph.jsonl log.graph.jsonl frames.graph.jsonl > combined.graph.jsonl

eg query error-owners log:v3:<hex> --graph combined.graph.jsonl
eg query error-owners parse_config --graph combined.graph.jsonl --format text
```

## Routing and scoring

1. **Routing.** Only frames labeled `resolved` or `path_only` are routed.
   `ambiguous` and `unresolved` frames are tallied under `unrouted_frames` and
   never guessed onto a candidate. A routable frame whose target is absent from
   the store or carries no repo-relative path is tallied as
   `target_without_path`.
2. **Join.** Each landed `(repository, path)` is looked up with the
   `ownership` core at the repository head, scoped to the repository that owns
   the frame target (so a path shared by two repositories never mixes
   authors). A file deleted before head reports
   `ownership_status: "path_not_at_anchor"`; a repository with no `Commit`
   history reports `no_history`.
3. **Score.** With `hits(p)` the number of routed frames landing in path `p`
   and `share(a, p)` author `a`'s ownership share of `p`:

   ```text
   score(a) = Σ_p hits(p) × share(a, p)  /  Σ_p hits(p)
   ```

   Every score lies in `[0, 1]`. Frame mass landing on a file with no
   ownership row is reported as `unowned_frame_share` and never redistributed,
   so the owners' scores plus `unowned_frame_share` sum to one.
4. **Ranking.** Score descending, then `(author_email, author_name)`
   ascending. `--limit` (default 10, max 200) truncates after ranking and the
   answer states `truncated`.

`--threshold` (default 50) is forwarded to the per-file bus factor shown on
each `routed_paths` row; it does not affect the score.

## Output (JSON)

```json
{
  "ok": true,
  "handle": "log:v3:…",
  "signature_ids": ["log:v3:…"],
  "threshold_percent": 50,
  "routed_frame_count": 4,
  "unowned_frame_share": 0.25,
  "total_candidate_owners": 2,
  "truncated": false,
  "candidate_owners": [
    {
      "rank": 1,
      "author_name": "Bob Dev",
      "author_email": "bob@example.com",
      "score": 0.4166666666666667,
      "frame_hits": 3,
      "files": [
        {"repo_relative_path": "src/cold.rs", "file_record_id": "codegraph:…", "frame_hits": 1, "share": 1.0, "commits": 1}
      ]
    }
  ],
  "routed_paths": [
    {
      "repo_relative_path": "src/hot.rs",
      "frame_hits": 2,
      "frames": [{"signature_id": "log:v3:…", "frame_index": 0, "frame_resolution": "resolved", "target_record_id": "codegraph:…"}],
      "ownership_status": "owned",
      "file_record_id": "codegraph:…",
      "anchor_commit": "c3sha…",
      "total_commits": 3,
      "bus_factor": 1,
      "authors": [{"author_name": "Alice Dev", "author_email": "alice@example.com", "commits": 2, "share": 0.6666666666666666}]
    }
  ],
  "unrouted_frames": {"ambiguous": 1, "unresolved": 1, "target_without_path": 0},
  "diagnostics": [],
  "disclaimer": "Candidate owners are ROUTING LEADS …"
}
```

Every owner row cites the `File` record IDs its score draws from, and every
routed path cites the exact `(signature_id, frame_index, target_record_id)`
frames behind it, so an answer can be audited back to the graph.

Diagnostics (stable codes, exit 0): `no_routable_frames` when no frame was
routable, `no_owned_paths` when frames were routed but none landed on a file
with an ownership row.

## Exit codes

| Exit | Meaning |
| --- | --- |
| 0 | An answer, including an empty candidate set with a diagnostic |
| 1 | `ambiguous` fingerprint prefix (candidates listed), `invalid_threshold`, `invalid_limit` |
| 2 | `no_match` (the handle resolves to no signature), `no_history` (frames were routed but no landed repository carries `Commit` history, e.g. a plain `eg scan` graph) |

Errors print `{"ok": false, "error": {"code": …}}` on stdout.

## Guarantees and limits

- Read-only, local, no network. `--data-dir` reads a throwaway copy through the
  history-inclusive, log-retained read surface.
- Deterministic: byte-identical across runs and independent of record order.
- Mints no edge and adds no node kind, edge label, trust class, or schema
  version.
- Ownership is computed at the repository head; there is no `--at`/`--as-of`
  in this slice. A file the error names that was deleted before head stays
  visible as `path_not_at_anchor`.
- `author_email` is redaction-eligible PII under the same contract as
  `eg query ownership` (`docs/schema/redaction.md`). Text output control-
  sanitizes and bounds author identities and sanitizes paths.
- Every frame weighs the same; frame depth is not used as a signal.
