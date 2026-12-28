**Verdict: pursue.** The new `blast_radius` (#793) says that the best guesses come first. They do not: its order finds the true callers about as often as chance. An order by the owner type of the target puts 83% of them in the first 20 rows, against 50% today and 48% by chance. All pre-registered lines are cleared.

This is an assay, not a change. The prototype does not merge.

## 🎯 Question

`possible_callers` lists calls that the resolver could not decide. Does an order by evidence put the true callers into the first 20 rows more often than the order of #793, by at least 0.15 of recall?

**Decider:** Mark, before step 5 of ADR `the-database-is-the-engine` puts these tools behind `eg serve`.

## ⚖️ Pre-registration

[PREREG.md, commit 3674a8a](https://github.com/autumn-foundation/egregore/blob/3674a8a/prospect/2026-12-28-guess-order/PREREG.md), pushed before the apparatus was written. The lines did not move.

| Line for pursue | Needed | Measured |
|---|---:|---:|
| Recall in the first 20 rows, new order | ≥ 0.60 | **0.832** |
| Gain over #793 | ≥ 0.15 | **+0.329** |
| Gain in the worst corpus (h2) | ≥ 0.05 | **+0.116** |
| Lower 95% bound of the gain | > 0.05 | **+0.295** (upper 0.356) |

## 🔍 Prior art

#589 and #667 measured the precision of `resolved` edges, not the order of guesses. #748 decided that no guess is dropped, so this only orders them. Sourcegraph narrows its search-based candidates by file extension and imports, and its [docs](https://sourcegraph.com/docs/code-navigation/search-based-code-navigation) give no recall. [AutoPruner](https://arxiv.org/abs/2209.03230) prunes false call edges with a trained model. No source answered the question for name-only candidates in Rust.

## 🧪 The orders

- **#793:** `choices`, then path. Methods with one name share one candidate set, so `choices` is usually equal. In 84% to 97% of the targets of each corpus, row 1 and row 21 have the same `choices`, and the path decides.
- **New order**, by the first that holds. `O` is the owner type of the target.
  1. The source of the caller names `O`.
  2. The caller is in the file of the target.
  3. The file of the caller names `O`.
  4. The caller is in the same crate.
  5. Any other. Ties keep the order of #793.
- **Chance:** the expected value of a random order.

The rows come from the code of #793 at 7050473, with only the 200-row cut lifted. The truth is what rust-analyzer 1.95.0 resolved.

## 📊 Results

Recall of the true callers in the first 20 rows, for targets with more than 20 guesses and at least one true caller:

| Corpus | Targets | Chance | #793 | New order | Gain | Made worse |
|---|---:|---:|---:|---:|---:|---:|
| egregore | 427 | 0.293 | 0.332 | 0.807 | +0.475 | 0.5% |
| toml | 157 | 0.469 | 0.448 | 0.854 | +0.406 | 5.1% |
| regex | 485 | 0.438 | 0.460 | 0.871 | +0.411 | 2.3% |
| jiff | 371 | 0.428 | 0.411 | 0.798 | +0.387 | 3.0% |
| clap | 131 | 0.641 | 0.676 | 0.859 | +0.182 | 4.6% |
| h2 | 93 | 0.588 | 0.689 | 0.805 | +0.116 | 3.2% |
| **Mean of the six** | 1,664 | 0.476 | 0.503 | 0.832 | +0.329 | |

- **Rows past 200 are cut.** In egregore, the first 200 rows of #793 hold 68% of the true callers on average, and those of the new order 94%.
- **No single rule is enough.** Alone, "the file names `O`" gives 0.755, "the caller names `O`" 0.681, "same crate" 0.649 and "same file" 0.638.
- **Worst case:** `Repository::path` in egregore has 2,707 guesses and one true caller. #793 shows it in the first 20, and the new order does not.
- All six corpora passed the validity gate (94% to 99% of the calls judged). A second dump of each was byte-identical.

**Not covered.** Short lists, which need no order. Targets with no true caller among the guesses (130 of 557 judged long lists in egregore): there every order is noise. Python, TypeScript and Go. `possible_callees`. Whether agents act better on a better order.

## Stubs

1. The order runs in Python over a dump, not in `radius.rs`.
2. Rule 3 read the whole text of a file, and the store does not keep that. A **post-hoc** check with only function sources and `use` lines gives 0.822 (gain +0.319, worst +0.071). This was not registered and is not in the verdict.
3. The owner type comes from the text of the qualified name. A method declared in a trait has a name without its trait, so rules 1 and 3 never hold for it (16 of 1,664 targets have no owner).
4. The crate is the nearest `Cargo.toml` on disk.
5. Speed was not measured. The widest list in egregore needs the source of 5,779 callers, 8 MB.

## 🏁 Verdict and 💰 cost to build

Order `possible_callers` by evidence before step 5. It is a local change in `crates/egregore-tools/src/radius.rs`: rows, counts and store layout stay.

- The four rules as a pure rank function, with tests (stubs 1 and 3).
- Rule 3 from function sources and imports in the store (stub 2), and the crate from the manifest files in the store (stub 4).
- A field on the row that says which rule placed it, so that an agent sees why. My suggestion, not measured.
- Gates: **Ledger or Bolt** for `cargo xtask store` (500 MB, 2 s) on the widest list (stub 5). If it is too slow, store the identifiers of a function at scan time, which is a schema question for **Keystone**. **Warden** and **Ballast** have nothing to check: no new input and no new dependency.
- Until then, "the fewest choices come first" in `docs/schema/tools.md` is true of the sort, but it should not be read as "the best ones first".

## 🔬 Reproduce

Branch `claude/project-thread-d7b5wq`, folder [`prospect/2026-12-28-guess-order`](https://github.com/autumn-foundation/egregore/tree/claude/project-thread-d7b5wq/prospect/2026-12-28-guess-order), marked non-production:

```bash
# clone the six repositories into WORKDIR at the commits in PREREG.md, then
rustup component add rust-analyzer --toolchain 1.95.0
prospect/2026-12-28-guess-order/run.sh WORKDIR
```

About 15 minutes on 4 cores, most of it the build and the index of egregore.
