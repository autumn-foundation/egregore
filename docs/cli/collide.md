# `eg collide`

Two branches pass their tests. Git merges them without a conflict. Does the result
still build?

Git compares lines. When one branch adds a field to a struct and another branch writes
a new literal of that struct in another file, no line meets, and the merge does not
build. `eg collide` merges the branches in a private folder, reads the result as Rust,
and lists what fits on each branch and **not in their merge**. It builds nothing.

```sh
eg collide origin/trunk my-branch                 # did trunk move under my branch?
eg collide origin/trunk branch-a branch-b branch-c  # every pair of the four
```

```text
eg collide REVISION REVISION... [--repo-path DIR] [--format text|json]
```

Each revision is a branch, tag or commit that the repository already has; nothing is
fetched. Every two of them are compared, in the order given. Uncommitted work is not
read: commit it first.

## Example

```text
origin/trunk + erase: 1 break, 1 conflict
  variant_not_matched: a `match` on `Step` has no arm for `Erase`
    changed: src/engine/extract/write.rs:80 engine::extract::write::Step (erase)
    src/engine/extract/tests.rs:377 engine::extract::tests::a_new_extractor_plans_no_step (origin/trunk)
  conflict, not judged: tests/engine/records/writes.rs
```

The branch `erase` adds a variant to `Step`. Since it left trunk, trunk got a test with a
`match` on `Step`. `changed` is the item, on the side that changed it. The lines under it
are the places on the other side that count on the item as it was.

## The breaks

| `code` | One side | The other side |
| --- | --- | --- |
| `arguments_changed` | changes how many arguments a function takes | calls it |
| `fields_changed` | adds, removes or renames a field | writes `T { .. }` as a value or a pattern |
| `name_gone` | removes or renames an item or a field | uses the name |
| `path_gone` | moves an item to another module | imports it from the old one |
| `variant_not_matched` | adds an enum variant | adds a `match` with no arm for the rest |
| `trait_items_changed` | adds a required item to a trait, or removes one | adds an `impl` of it |
| `declared_twice` | adds an item | adds one of the same name to the same module or `impl` |
| `length_changed` | adds an entry to `[T; 3]` and makes it `[T; 4]` | does the same with another entry |
| `number_taken` | adds `0018-a.md` | adds `0018-b.md` to the same folder |
| `same_value` | changes a constant from 57 to 58 | does the same, for another reason |

The last two build, so no compiler and perhaps no test notices them. They matter for
version constants, migrations and numbered documents. `number_taken` looks only at folders
whose numbered files each have their own number so far. `same_value` is not told when the
two files are equal: then it is one change that both branches have.

## The answer

`result.revisions` has each `name` with its `commit`. `result.pairs` has one entry for
every two revisions:

| Field | Meaning |
| --- | --- |
| `left`, `right` | the names as given |
| `merge_base` | the newest commit that both have |
| `relation` | `diverged`, or `contained` when one has all commits of the other and there is nothing to merge |
| `breaks` | `code`, `detail`, `changed`, and `places` (`total`, and at most 5 `rows`) |
| `conflicts` | files that Git itself cannot merge |
| `not_read` | changed files that were not judged, with a `reason` |

`changed` and each place have `revision`, `path`, `line`, and the `record_id` and `name` of
the symbol around the line, as `eg scan` of that revision gives them. They are `null` outside
of a symbol. An item that is gone is cited where the other side still has it. Lists have a
`total` and at most 20 `rows`. Breaks are sorted by code, then by detail.

`reason` is `language_not_supported` (Python, TypeScript, Go) or `parsed_in_part` (a syntax
error, or code more than 300 levels deep). Other files, such as documents, are not listed.

Files that `[scan]` in `egregore.toml` leaves out are not judged and not listed. As with every
command, that is the `egregore.toml` of the folder you run it in.

The exit code is 0 for every answer. A script reads the totals:

```sh
eg collide origin/trunk HEAD --format json | jq '[.result.pairs[].breaks.total] | add'
```

## Refusals

A refusal prints `{"ok":false,"error":{"code":…,"message":…}}` and exits with 2.

| Code | Meaning |
| --- | --- |
| `not_a_git_repo` | the folder is not the root of a Git repository |
| `missing_commit` | a revision names no commit here; fetch it first |
| `no_merge_base` | two revisions share no commit; a shallow clone can cause this |
| `git_too_old` | `git merge-tree --write-tree` needs Git 2.38 |

## How it decides

A name is compared by its spelling and its shape (arguments, fields), not by its type. Read
alone, a tree that builds has thousands of names that nothing in it declares, because they
come from other crates. So nothing is judged alone. A problem is told when the merge has it
and neither branch has it. The design is in
[ADR problems-only-the-merge-has](../adr/problems-only-the-merge-has.md).

## Limits

- Rust only, by names and shapes. A changed parameter type, return type, visibility, trait
  bound or lifetime is not seen. Neither is changed behavior. **Zero breaks is no promise:
  build and test the merge.**
- Two functions of one name can hide a break: a call that fits either of them is taken as good.
  This holds most of all for methods, whose receiver type is not known.
- A file with a conflict is not judged, and items it declares count as they are on either
  side. Solve the conflict, commit, and run the command again.
- Code inside a macro call is read when it is written like arguments, as in
  `assert_eq!(a, b)`. Code that a macro makes, and `cfg` of a whole module, are not followed.
- `merge` settings in `.gitattributes` are ignored, so that no program they name can run. A
  file with `merge=union` can show a conflict that `git merge` would not have.

Nothing is checked out and nothing in the repository is written. The merged tree goes to a
temporary folder that borrows the repository's objects.
