# `eg query clone-divergence`

Which near-clone pairs had one copy edited while the other was left alone?

```bash
eg scan-history . --out history.graph.jsonl
eg query clone-divergence --graph history.graph.jsonl --under src
eg query clone-divergence --graph history.graph.jsonl --rename-insensitive --format text
eg query clone-divergence --data-dir .egregore --repo my-repo --max-commits 200 --limit 10
```

```text
eg query clone-divergence (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--under <PREFIX>] [--min-similarity PERCENT] [--min-tokens N]
    [--rename-insensitive] [--limit N] [--format json|text]
    [--max-commits N | --commits-since <RFC 3339>] [--history-budget RECORDS]
```

## Why

`eg query near-clones` (#544) says *these two functions are copies of each
other today*. It cannot say whether that matters. The copy that bites is the
one where somebody fixed a bug in one twin and never touched the other: the
classic missed fix. The Echo refactoring persona recorded exactly this gap
("needs a missed-fix check", "not yet evaluated for history") for every clone
class it found, and checked it by hand with `git log`.

The graph already holds both halves: `near-clones` finds the twins at HEAD,
and a `scan-history` store holds every commit's body of each twin. This lane
joins them. For every near-clone pair at the current commit, it walks
the commits where both twins existed and sorts each body change into a
**co-edit** (both twins changed in the same commit, the fix was carried over)
or a **lone edit** (one twin changed, the other did not). Pairs with lone
edits are ranked; the strongest lead is a **twin split**: the two bodies were
identical apart from their own names at the parent commit, and the lone edit
made them differ.

## How it is computed

1. **Corpus.** Every Rust `Symbol` with `symbol_kind` `function` or `method`
   in `--repo` scope that has a snapshot at its repository's **anchor**: the
   stamped HEAD when it is indexed, else the newest indexed commit (the anchor
   `hotspots`, `recency` and `churn` use, never wall-clock time). Only the
   anchor and its ancestors are read; `off_line_commit_count` on the anchor
   says how many indexed commits do not lead to it
   ([two lines of one repository](corpus-modes.md#two-lines-of-one-repository)).
   `--under` filters on the anchor path. A symbol deleted before the anchor
   is not live and never pairs (history replay writes no tombstone for a
   deletion between commits). An active tombstone removes a symbol.
2. **Twins at HEAD.** The anchor bodies are paired exactly as
   [`near-clones`](near-clones.md) pairs them: Tree-sitter leaf tokens
   (identifiers and literals abstracted under `--rename-insensitive`),
   5-token shingles, exact Jaccard similarity, `--min-similarity` and
   `--min-tokens` floors, the AllPairs prefix join. One difference: the
   token after the first `fn` (the twin's own name) is masked, so two copies
   that differ only in what they are called compare as identical. Identity
   is always judged on VERBATIM tokens (own name masked), even under
   `--rename-insensitive`, so a fix that only changes a literal still counts.
   Identical pairs at HEAD have not diverged; they are counted in
   `exact_pairs_excluded`.
3. **Co-live commits.** For a pair, the commits where both twins have a
   snapshot, in topological order. The first is `twin_since_commit`. A
   co-live commit with no parent where both twins existed (the commit that
   made the copy, or brought one back) is not an edit.
4. **Edits.** A twin is *edited* at a commit when its stored body (the
   comment-stripped, whitespace-collapsed body, #206) differs from its body at
   every **co-live parent**, a parent where both twins existed. A merge that
   keeps the body of one co-live side is therefore not a second edit. Both
   twins edited is a **co-edit**; one twin edited is a **lone edit**.

   A copy pasted on one branch while the original is fixed on another meets
   the fix only at the merge, so **the merge is the lone edit** (#648). Its
   `merged_in` names where the body came from: `parent_commit`, the merge
   parent without the other twin that holds it, and `introduced_by_commit`,
   the commit on that line that wrote it (`null` when that is older than the
   indexed history or the window). If the line changed the twin several times,
   only the commit that wrote the merged body is named. `merged_in` is absent
   on every other lone edit, including a merge whose result matches no such
   parent.
5. **Similarity over time.** Each lone edit carries the pair similarity
   before (at the first parent where both twins existed) and after. A lone
   edit that lowers it is **diverging**. A lone edit whose parent bodies had
   the same tokens apart from the own-name token is a **twin split**. `peak_similarity_basis_points` is the
   highest similarity seen at `twin_since_commit` or after any edit (earliest
   commit on a tie); `divergence_basis_points = peak - head`.
6. **Pairs reported.** Only pairs with at least one lone edit. A pair whose
   edits were all co-edits is counted in `lockstep_pair_count`; a pair that
   never changed while both twins lived is counted in `untouched_pair_count`.

Ranking is byte-stable: `twin_split_count` descending, then
`diverging_lone_edit_count`, `divergence_basis_points` and `lone_edit_count`
(all descending), then `a.record_id` and `b.record_id` ascending. Within a
pair, `a` holds the lower record ID and lone edits are in topological commit
order. No body or token text is ever emitted.

## Options

| Flag | Default | Range | Meaning |
| --- | --- | --- | --- |
| `--repo` | all | | Restrict to one repository ([query.md](query.md#repository-scope---repo-issue-67)). |
| `--under` | all | | Only twins whose anchor path is under this repo-relative prefix. |
| `--min-similarity` | `80` | `50..=100` | Pair floor at HEAD, percent Jaccard. |
| `--min-tokens` | `40` | `10..=100000` | Skip anchor bodies with fewer tokens. |
| `--rename-insensitive` | off | | Abstract identifiers and literals before shingling (HEAD pairing and the before/after similarities). |
| `--limit` | `50` | `1..=500` | Pairs returned; `truncated` says when more exist. |
| `--max-commits` / `--commits-since` | all | | ADR 0016 window: rebuild only these commits. Edits before the window are not seen. |
| `--history-budget` | `1000000` | | Refuse a rebuild that would emit more records (`history_read_over_budget`). |

## Output

One JSON line:

```json
{"ok":true,"result":{"disclaimer":"Leads, not proof: …","ranking_basis":"…","tie_break":"…",
 "edit_basis":"…","token_mode":"verbatim","shingle_width":5,"min_similarity_percent":80,
 "min_tokens":40,"anchors":[{"repository_id":"…","repository":"…","commit_sha":"…"}],
 "compared_symbol_count":412,"skipped_small_symbol_count":120,"skipped_without_body_count":0,
 "exact_pairs_excluded":3,"head_pair_count":17,"lockstep_pair_count":2,"untouched_pair_count":11,
 "total_pair_count":4,"returned_pair_count":4,"truncated":false,
 "pairs":[{"rank":1,
   "a":{"record_id":"codegraph:v…","qualified_name":"crate::lex::scan_a","repo_relative_path":"src/lex.rs","span":{…},"token_count":88},
   "b":{"record_id":"codegraph:v…","qualified_name":"crate::lex::scan_b",…},
   "head_similarity_basis_points":8125,"twin_since_commit":"4f0c…","twin_since_similarity_basis_points":10000,
   "peak_similarity_basis_points":10000,"peak_commit":"4f0c…","divergence_basis_points":1875,
   "co_edit_count":1,"lone_edit_count":1,"diverging_lone_edit_count":1,"twin_split_count":1,
   "lone_edits":[{"commit":"9ad3…","valid_time":"2026-01-03T00:00:00Z","edited":"a",
     "edited_record_id":"codegraph:v…","similarity_before_basis_points":10000,
     "similarity_after_basis_points":8125,"twin_split":true,
     "merged_in":{"parent_commit":"77b1…","introduced_by_commit":"c02e…"}}]}],
 "corpus_mode":"union","corpus_mode_source":"default","corpus_disclaimer":"…"}}
```

`--format text` prints one header line, the disclaimer, then per pair one line
citing both twins by `name @ path:start-end` and one indented line per lone
edit, ending in `merged in from <commit>` when a merge brought the edit in.
Paths and names are control-character sanitized.

## Exit codes

| Code | Meaning |
| --- | --- |
| `0` | An answer, including an empty one (`empty_reason: "no_lone_edits"`). |
| `1` | Load error, a bound out of range (`invalid_limit` naming the flag), unknown/ambiguous `--repo`. |
| `2` | `no_history`: the store has no `Commit` node (run `eg scan-history`); `no_match`: no live Rust function or method in scope at the anchor; or a refused history window / over-budget read. |

## Honest limits

- **Identity is the ADR-0004 record ID** (path + qualified name). A twin that
  was renamed or moved starts a new identity; its edits before the move are
  not on this pair. Pairs are judged only over the commits both identities
  share.
- **Only pairs that are still near-clones at HEAD.** Twins that drifted
  below `--min-similarity` are not listed; lower the floor to see them.
- **Rust only**, like `near-clones`: only Rust summaries carry bodies.
- **A lone edit is not a bug.** Twins are often meant to differ (a
  deliberate divergence). The lane says where a fix *could* have been
  missed; reading both bodies decides.
- **One fix can be several lone edits.** Two long-lived branches that each
  merge the same fix are two merges, so two lone edits; they share one
  `introduced_by_commit`. A cherry-picked fix counts once per commit.
- **Twins that first meet at a merge** (no parent had both) start at that
  merge; what either line did before is not on the pair.
- A window (`--max-commits`, `--commits-since`) hides edits before it, and
  `twin_since_commit` is then the oldest windowed commit, not the copy.
