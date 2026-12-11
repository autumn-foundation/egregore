# `eg query near-clones`

Pair Rust functions whose bodies are almost, but not exactly, the same: the
copy whose variables were renamed, or that grew one extra statement.

```bash
eg query near-clones --graph graph.jsonl --under src
eg query near-clones --graph graph.jsonl --rename-insensitive --min-similarity 90 --min-tokens 150 --format text
eg query near-clones --data-dir .egregore --repo my-repo --limit 20
```

```text
eg query near-clones (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--under <PREFIX>] [--min-similarity PERCENT] [--min-tokens N]
    [--rename-insensitive] [--limit N] [--at-head | --all-history]
    [--format json|text]
```

## Why

`eg query clones` (#216) groups byte-identical bodies. The copies that cause
missed fixes are usually not byte-identical: someone pasted a function,
renamed the locals, and changed one branch. A hash cannot see that copy.
The Lodestone census (issue #532) recorded the Echo refactoring persona
writing its own Python token-window detector because `eg query clones` only
finds exact copies. This lane answers the near-copy question from facts the
graph already holds, with citable handles and a byte-stable answer.

## How a pair is scored

1. **Corpus.** Live Rust `Symbol` nodes with `symbol_kind` `function` or
   `method`, in `--repo` / `--under` scope. One version speaks for each
   record ID: temporal versions are picked by `(valid_time, git_commit)`,
   never by record order; otherwise the last write wins; tombstoned IDs drop
   out. HEAD-anchored by default over a scan-history store (see
   [corpus-modes.md](corpus-modes.md)).
2. **Tokens.** The comment-stripped, whitespace-collapsed body the extractor
   stores in every symbol summary (#206) is re-parsed with Tree-sitter and
   its leaf tokens are taken in order. No regex split. With
   `--rename-insensitive`, every identifier (`identifier`,
   `field_identifier`, `type_identifier`, `shorthand_field_identifier`)
   becomes `$id` and every literal (string, raw string, char, integer,
   float, boolean, taken whole) becomes `$lit`. Primitive types and keywords
   stay as written.
3. **Shingles.** The token sequence becomes a set of 5-token windows. Each
   window is identified by the first 128 bits of BLAKE3 over its tokens,
   each followed by a `0x1f` separator.
4. **Similarity.** The exact Jaccard index `shared / union` of two shingle
   sets. A pair is reported when `shared * 100 >= min_similarity * union`
   (integer arithmetic, no floats).

Bodies with fewer than `--min-tokens` tokens are skipped and counted in
`skipped_small_symbol_count`: short helpers look alike by construction.
Symbols whose summary carries no body are counted in
`skipped_without_body_count`.

Byte-identical bodies (same BLAKE3 over the stored normalized body) are
**not listed**: they are `eg query clones`' answer. Each such qualifying pair
is counted in `exact_pairs_excluded`. A `--rename-insensitive` pair can still
score 100% when the bodies differ only in names or literals; that is the
Type-2 clone this mode exists for.

### Exact join, not sampling

All pairs are found with the AllPairs prefix filter: shingles are ranked
rarest-first (ties on the hash), and only the first `n - ceil(t * n) + 1`
shingles of each set are indexed. If `J(x, y) >= t` then
`|x ∩ y| >= ceil(t * max(|x|, |y|))`, so the two sets share at least one
indexed shingle and the filter never drops a qualifying pair. Every
candidate is then verified by an exact intersection. The answer is the same
as a brute-force all-pairs scan; the unit test
`prefix_join_equals_brute_force_on_random_families` pins this over 200
seeded random families at six thresholds. No MinHash, no randomness.

## Options

| Flag | Default | Range | Meaning |
| --- | --- | --- | --- |
| `--repo` | all | | Restrict to one repository ([query.md](query.md#repository-scope---repo-issue-67)). |
| `--under` | all | | Restrict to paths at or under this repo-relative prefix (segment-aware: `src` does not match `srcx/`). |
| `--min-similarity` | `80` | `50..=100` | Similarity floor in percent. |
| `--min-tokens` | `40` | `10..=100000` | Token floor per body. |
| `--rename-insensitive` | off | | Abstract identifiers and literals first (Type-2 clones). |
| `--limit` | `50` | `1..=500` | Pairs returned; `truncated` says when it cut. |
| `--at-head` / `--all-history` | HEAD-anchored | | Corpus mode; together they are `unsupported_combination`. |
| `--format` | `json` | `json`, `text` | |

## Output

`--format json` prints one JSON object on one line (this repository, `--under src --limit 1`, wrapped and trimmed here):

```json
{"ok":true,"corpus_mode":"head_anchored","corpus_mode_source":"default","corpus_disclaimer":"…",
 "disclaimer":"Leads, not proof: …","token_mode":"verbatim","shingle_width":5,
 "min_similarity_percent":80,"min_tokens":40,"compared_symbol_count":4208,
 "skipped_small_symbol_count":683,"skipped_without_body_count":0,"exact_pairs_excluded":248,
 "total_pair_count":208,"returned_pair_count":1,"truncated":true,
 "pairs":[{"rank":1,"similarity_basis_points":9774,"shared_shingles":173,"union_shingles":177,
   "a":{"record_id":"codegraph:v11:14ac…","qualified_name":"languages::cross_file::normalize_absolute_trait_path",
        "repo_relative_path":"src/languages/cross_file.rs","span":{"start_line":2950,"end_line":2976,…},"token_count":209},
   "b":{"record_id":"codegraph:v11:3c49…","qualified_name":"languages::rust::…::normalize_local_trait_path",
        "repo_relative_path":"src/languages/rust.rs","span":{"start_line":2771,"end_line":2797,…},"token_count":209}}]}
```

- `similarity_basis_points` is `shared * 10000 / union`, rounded down.
- `a` always holds the lower record ID.
- Pairs order by exact similarity descending (cross-multiplied, so no float
  ties), then `shared_shingles` descending, then `a.record_id`, then
  `b.record_id`.
- No body or token text is ever emitted: rows carry record IDs, names, paths,
  spans and integer counts only. Text output passes names and paths through
  the shared control-character sanitizer.

`--format text` prints a summary line, the disclaimer, and one line per pair:

```text
#1 97.74% (173/177 shingles) cross_file::normalize_absolute_trait_path @ src/languages/cross_file.rs:2950-2976 (209 tokens)  ~  … @ src/languages/rust.rs:2771-2797 (209 tokens)
```

## Exit codes

| Code | Outcome |
| --- | --- |
| `0` | An answer. An empty pair list carries `empty_reason: "no_near_clone_pairs"`. |
| `1` | A bound out of range (`invalid_limit`, naming the flag) or `--at-head` with `--all-history` (`unsupported_combination`). |
| `2` | No live Rust function or method in scope (`no_match`). |

## Honest limits

- Rust only, functions and methods only, matching `eg query clones`.
- Symbol-level: a duplicated block inside two otherwise different functions
  scores low. Window-level clone detection is out of scope.
- Pairs, not classes: similarity is not transitive, so a family of `k`
  near-copies shows up as up to `k(k-1)/2` rows. Use `--under` and
  `--min-tokens` to focus.
- A shingle is a 128-bit hash prefix. Two different windows colliding would
  need a 128-bit BLAKE3 collision.
- Nested functions are their own symbols, and an outer body contains the
  inner one's tokens.
- Not exposed over MCP or the daemon.

## On this repository

Over a plain `eg scan` of Egregore itself (trunk `0312b0a`, debug build, about
20 s and the same memory as any `--graph` lane): `--under src` compares 4,208
functions and reports 208 pairs at 80%.
`--rename-insensitive --min-similarity 90 --min-tokens 150` shows
`query::unsafe_sites::unsafe_sites`, `query::debt_markers::debt_markers` and
`query::unwrap_expect::unwrap_expect_sites` at 100%: three ~280-line bodies
that differ only in names and literals.
