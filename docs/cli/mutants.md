# `eg mutants`

Which small breaks of a change would no test notice? A test that runs a line does
not always check it. The way to know is to break the line and see whether a test
fails. Each such break is called a mutant.

`eg mutants` finds the breaks in the Rust lines that a change adds, says which
tests reach each function, and writes **one patch that holds all of them**, each
behind its own switch. One build then tries them all.

```sh
eg mutants                               # uncommitted work
eg mutants --range trunk..my-branch      # what a branch adds
eg mutants --under src/parser.rs         # all code at a path
eg mutants --patch /tmp/mutants.patch    # also write the patch
```

```text
eg mutants [REPO] [--range BASE..HEAD | --under PATH] [--patch FILE]
    [--skip NUMBER]... [--format text|json]
```

`--range BASE..HEAD` compares `HEAD` with the commit where it left `BASE`, as
[`eg risk`](risk.md) does. The command builds nothing, runs nothing, and writes
only `FILE`. New files that Git does not track yet are part of uncommitted work;
`--under` reads the files that Git tracks.

## Try the mutants

The patch needs the code it was made from: the working tree, or a checkout of
`HEAD` of the range.

```sh
eg mutants --patch /tmp/mutants.patch --format json > /tmp/mutants.json
git apply /tmp/mutants.patch
export RUSTFLAGS=--cap-lints=warn      # the switches are not good style
cargo test                             # must pass: no mutant is on

for id in $(jq '.result.functions[].mutants[].id' /tmp/mutants.json); do
  rm -f /tmp/reached
  if EG_MUTANT=$id EG_MUTANT_REACHED=/tmp/reached timeout 300 cargo test >/dev/null 2>&1
  then
    if [ -e /tmp/reached ]; then echo "$id: no test noticed"
    else echo "$id: no test came to it"; fi
  fi
done

git apply -R /tmp/mutants.patch
```

- `EG_MUTANT` is the number of the mutant to switch on. Unset, or with any other
  value, the code does what it did before.
- `EG_MUTANT_REACHED` names a file that is written when the mutant has a say: the
  code runs, and the break can make a difference there. Without the file, the tests
  passed because they never came to that.
- Keep the `timeout`. A mutant can make a loop run for ever, and a test that
  hangs has noticed it.
- Put a test filter after `cargo test` to save time. The tests listed for a
  function are a start.
- A program that a test starts gets the variables too, unless the test clears its
  environment.

If a mutant does not compile, rustc points at its `eg_mutant!("NUMBER")`. Make the
patch again with `--skip NUMBER`. The other mutants keep their numbers.

### Example

```rust
pub fn free_shipping(total: u32, member: bool, code: bool) -> bool {
    if total < 50 {
        return false;
    }
    member || code
}
```

One test checks that a member ships for free with 80 and not with 20. It runs every
line. Of the five mutants the loop reports two: `<` as `<=` in the second line (`no
test noticed`, nobody tries 50), and `code` without a say (`no test came to it`,
nobody tries a code).

## The mutants

| `kind` | The break | Where |
| --- | --- | --- |
| `boundary` | `<` becomes `<=`, `>` becomes `>=`, and the reverse | every comparison on one line |
| `equality_flipped` | `==` becomes `!=`, and the reverse | outside conditions, which are pinned instead |
| `always_true` | the condition always holds | `if` and match guards, unless the condition is an `&&` |
| `always_false` | the condition never holds | `if`, `while` and match guards, unless the condition is an `\|\|` |
| `condition_ignored` | one side of `&&` or `\|\|` has no say | every side, except an `&&` in the condition of a `while` |
| `call_removed` | the call does not happen | `f(x);`, `f(x)?;`, `f(x).await?;` |
| `offset_dropped` | the number becomes `0` | a whole number added with `+` or taken away with `-` |

Each one type-checks by its form: it joins a `bool` to a `bool`, repeats a
comparison that is already there, or leaves out a statement. That is why all of
them can share a build. The patch only adds text within lines, so every line keeps
its number.

## The answer

`functions` lists the changed functions that have mutants, by place. Each has its
`record_id`, `path`, `line`, its `mutants` (`id`, `kind`, `line`, and `column`
counted in bytes from 1), and `tests`: the tests that reach it within three
resolved calls, nearest first. `tests.total` counts all, `tests.rows` has five.

| Field | Meaning |
| --- | --- |
| `base`, `head` | the commits compared; `head` is `null` for the working tree, and both are with `--under` |
| `total` | mutants in the patch |
| `left_out` | numbers left out by `--skip` |
| `skipped` | places that look like a mutant and are none, by reason |
| `not_read` | files of the change that were not read, or not all of them, with a `reason` |

`skipped` counts `const_context` (the compiler evaluates it), `multi_line_operand`
(a comparison over several lines), `may_not_return` (`exit`, or a function that
returns `!`) and `ends_borrow` (`drop` and `forget`).

`reason` is `language_not_supported`, `does_not_parse`, `parsed_in_part` (the rest
of the file has its mutants), `unreadable` or `unusual_path` (a quote, a backslash
or a control character in the path).

A change without mutants is an answer with `total: 0` and an empty patch.

## Refusals

A refusal prints `{"ok":false,"error":{"code":…,"message":…}}`.

| Exit | Code |
| --- | --- |
| 1 | `malformed_range`, `unknown_mutant` |
| 2 | `not_a_git_repo`, `unborn_head`, `missing_commit`, `no_merge_base`, `no_rust_files` |

## Limits

- Rust only.
- A mutant that no test notices is a lead. Some breaks change nothing that
  matters, such as a removed `Vec::reserve`.
- Code inside a macro call is not broken: `assert!(a < b)`, `matches!(..)`,
  `json!(..)`. Neither are tests, or code outside a function.
- A few mutants do not compile. The known case is a removed call that ended a
  borrow, as in `guard.release();`.
- The tests listed come from resolved calls. A test that runs the built program is
  not among them, but it notices mutants like any other.
- The switch needs `std` and Rust 1.70 on the machine that runs the tests. A
  `#![no_std]` crate works there.
- The patch holds source text. Treat the file like the code.
- In a working tree, Git may run a `filter.<driver>.clean` program that the
  repository's own `.git/config` defines, as with [`eg risk`](risk.md). Use
  `--range` on a repository whose `.git/config` you have not read.
