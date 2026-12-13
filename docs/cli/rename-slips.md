# `eg query rename-slips`

Find the one name a copy-paste forgot to rename: in Rust functions with the
same token shape, a position where one copy breaks the renaming it follows
everywhere else.

```bash
eg query rename-slips --graph graph.jsonl
eg query rename-slips --graph graph.jsonl --under src --min-corroboration 2 --format text
eg query rename-slips --data-dir .egregore --repo my-repo --limit 20
```

```text
eg query rename-slips (--graph <PATH> | --data-dir <DIR>) [--repo <SELECTOR>]
    [--under <PREFIX>] [--min-tokens N] [--min-corroboration N] [--limit N]
    [--at-head | --all-history] [--format json|text]
```

## Why

A pasted function whose variables were renamed has a classic bug: the one
occurrence that was missed. The copy says `right` five times and `left` once,
where the original said `left` all six times. The code compiles (both names
are in scope), the tests often pass, and a reviewer reads past it.

CP-Miner (Li, Lu, Myagmar, Zhou, OSDI 2004) found real Linux and FreeBSD
bugs with exactly this check. `eg query near-clones` (and `--families`) tells
you *which* functions are copies; this lane goes one step further and points
at the token inside a copy that looks like a missed rename. It runs on facts
the graph already holds (every Rust symbol summary carries its
comment-stripped body, #206), so it needs no source checkout, no build and no
model.

## How a slip is found

1. **Corpus.** The same corpus as [`near-clones`](near-clones.md): live Rust
   `Symbol` nodes with `symbol_kind` `function` or `method`, in `--repo` /
   `--under` scope, one version per record ID (temporal versions picked by
   `(valid_time, git_commit)`, tombstoned IDs dropped), HEAD-anchored by
   default over a scan-history store ([corpus-modes.md](corpus-modes.md)).
   Bodies under `--min-tokens` leaf tokens are skipped and counted.
2. **Tokens.** Each stored body is re-parsed with Tree-sitter. Every leaf
   token keeps its verbatim text and gets an abstract form: identifiers become
   `$id`, literals `$lit` (taken whole), everything else stays as written.
   These abstract forms equal `near-clones --rename-insensitive` tokens
   exactly (unit test `abstract_forms_equal_rename_insensitive_body_tokens`).
3. **Groups.** Bodies whose abstract token sequences are *equal* form a
   clone group: the same code shape with different names. Token `i` of one
   member lines up with token `i` of every other member, with no alignment
   heuristic. Groups whose members are all byte-identical are dropped (there
   is nothing to rename).
4. **Entities.** An identifier is mapped only to an identifier of the same
   role: a local or parameter, a field or method name (`.x`), a type name, a
   name an item declares (`fn name`), a macro name (`x!`) or a path segment
   (`a::b`). Inside macro token trees, where Tree-sitter sees only bare
   identifiers, the neighbouring `.`, `::` and `!` tokens decide the role.
   A local is further split by binding: each `let`, parameter, closure, `for`,
   `match` or `if let` pattern that (re)binds a name starts a new entity, and a
   `let` binding takes effect after its statement (a `for` or `if let` /
   `while let` binding after its iterator or scrutinee), so
   `let io = PollEvented::new(io)?;` and `for xs in xs` read the old name on
   the right.
5. **Slips.** For each ordered pair `(source, suspect)` in a group, each
   source entity is mapped to the suspect names at its aligned positions. When
   one target holds a strict majority of at least two positions, every
   position mapping to a *different name* is a slip in the suspect. Ties and
   single occurrences say nothing. A different binding of the same name is a
   shadowing difference, never a slip.
6. **Merge and rank.** Slips are merged per `(suspect, token)` across
   sources; `corroborating_member_count` says how many other members' renaming
   flags the position. Two slips in the same suspect that exchange their
   names (`found` and `expected` swapped) are linked by
   `reciprocal_token_index`: that pattern is usually a deliberate argument
   swap (`call(a, b)` in one copy, `call(b, a)` in the other), so it ranks
   after the others at equal corroboration. Swaps are matched against every
   unique-plurality candidate too, so a swap whose other half falls short of a
   strict majority (2 of 4) is still labelled; that other half is not listed.

Order: `corroborating_member_count` desc, slips without a reciprocal first,
`expected_occurrences` desc, `group_size` desc, then suspect record ID and
`token_index` asc.

## Options

| Flag | Default | Range | Meaning |
| --- | --- | --- | --- |
| `--repo` | all | | Restrict to one repository ([query.md](query.md#repository-scope---repo-issue-67)). |
| `--under` | all | | Restrict to paths at or under this repo-relative prefix (segment-aware). |
| `--min-tokens` | `40` | `10..=100000` | Token floor per body. |
| `--min-corroboration` | `1` | `1..=500` | Keep only slips seen from at least this many other group members. `2` keeps only slips a third copy confirms. |
| `--limit` | `50` | `1..=500` | Slips returned; `truncated` says when it cut. |
| `--at-head` / `--all-history` | HEAD-anchored | | Corpus mode; together they are `unsupported_combination`. |
| `--format` | `json` | `json`, `text` | |

## Output

`--format json` prints one JSON object on one line (the integration fixture,
wrapped and trimmed):

```json
{"ok":true,"corpus_mode":"single_snapshot","corpus_mode_source":"default","corpus_disclaimer":"…",
 "disclaimer":"Leads, not proof: …","min_tokens":40,"min_corroboration":1,
 "compared_symbol_count":8,"skipped_small_symbol_count":5,"skipped_without_body_count":0,
 "clone_group_count":3,"grouped_symbol_count":7,"total_slip_count":5,"returned_slip_count":5,
 "truncated":false,
 "slips":[{"rank":1,
   "suspect":{"record_id":"codegraph:v11:…","qualified_name":"right::right_margin",
              "repo_relative_path":"src/right.rs","span":{"start_line":1,"end_line":10,…},"token_count":57},
   "token_index":39,"found_identifier":"left","found_occurrence":1,"found_occurrence_count":1,
   "expected_identifier":"right","expected_occurrences":5,"aligned_occurrences":6,
   "corroborating_member_count":2,"corroborating_record_ids":["codegraph:v11:…","codegraph:v11:…"],
   "group_size":3}, …]}
```

- `token_index` is the 0-based index among the body's Tree-sitter leaf
  tokens. The stored body is whitespace-collapsed, so there is no line number
  inside the span; `found_occurrence` of `found_occurrence_count` ("the 1st of
  1 uses of `left`") locates the token inside the cited span instead.
- `expected_occurrences` of `aligned_occurrences`: the suspect follows the
  predicted name at that many of the source entity's positions (from the
  source with the strongest majority).
- `reciprocal_token_index` is present only on a swap.
- **Only plain identifiers are emitted**: ASCII `[A-Za-z_][A-Za-z0-9_]*`
  (optionally `r#`-prefixed, not all underscores, at most 128 bytes). Any
  other identifier text is never mapped, so it can never appear. No literal,
  operator or statement text leaves the lane. Text output passes names and
  paths through the shared control-character sanitizer.

`--format text` prints a summary line, the disclaimer, and one line per slip:

```text
#1 right::right_margin @ src/right.rs:1-10 (57 tokens): `left` (occurrence 1 of 1, token 39) where its renaming says `right` (5 of 6 aligned); seen from 2 of 2 other member(s)
#2 edges::link_out @ src/edges.rs:10-17 (92 tokens): `peer` (occurrence 2 of 4, token 42) where its renaming says `anchor` (3 of 4 aligned); seen from 1 of 1 other member(s); swaps with token 44
```

## Exit codes

| Code | Outcome |
| --- | --- |
| `0` | An answer. An empty slip list carries `empty_reason: "no_rename_slips"`. |
| `1` | A bound out of range (`invalid_limit`, naming the flag) or `--at-head` with `--all-history` (`unsupported_combination`). |
| `2` | No live Rust function or method in scope (`no_match`). |

## Honest limits

- Rust only, functions and methods only, like `clones` and `near-clones`.
- Exact shape only: a copy that also gained or lost a statement is not in
  the group. CP-Miner tolerates gaps; this lane does not (yet).
- A slip is a lead. Deliberate differences look the same: a copy that
  really should use another variable at one spot, a constant that differs
  on purpose (`ValueRange::OPTIONAL` for two enum arms in clap), two tests
  that differ in exactly one name by design.
- Binding tracking is lexical and ignores block scopes. Both members of a
  group have the same tree shape, so the approximation splits them alike.
- Identifiers outside the ASCII allow-list are never mapped.
- Not exposed over MCP or the daemon.

## Field results

Plain `eg scan` graphs, default options, debug build (about 20 s on this
repository, the same memory as any `--graph` lane):

| Corpus | Functions compared | Clone groups | Slips | Reading |
| --- | ---: | ---: | ---: | --- |
| Egregore (trunk `f45b914`) | 6,769 | 265 | 12 | All 12 are reciprocal: test fixtures that pass `(caller, anchor)` in one copy and `(anchor, dep)` in the other. No missed rename. |
| ripgrep, serde, regex, crossbeam, aho-corasick | 4,792 | 331 | 0 | |
| tokio | 3,063 | 160 | 1 | `OnceCell::from` calls `Semaphore::new_closed()` where its sibling calls `new` (deliberate). |
| clap | 1,147 | 62 | 2 | `ArgAction::max_num_args` returns `OPTIONAL` for two arms (deliberate). |
| hyper | 639 | 30 | 2 | Deliberate. |
| rayon | 1,080 | 112 | 19 | Two `should_panic` tests that differ in exactly one name (by design), the rest reciprocal swaps in `min`/`max` pairs. |

Before role and binding tracking and the strict-majority rule, the same Egregore graph gave 119 slips and
tokio 7, nearly all from a local named like a method (`let output =
cmd.output()`), from macro token trees, and from shadowing
(`let listener = from_std(listener)`). Mature, reviewed code has few missed
renames; the lane's value is that it stays quiet enough to run on every
change.
