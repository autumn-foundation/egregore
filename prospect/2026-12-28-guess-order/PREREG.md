# ⛏️ Prospect pre-registration: does naming the owner type find the true callers among the guesses?

> NON-PRODUCTION APPARATUS, never merges. Registered 2026-12-28, before any apparatus was
> written or built and before any list of guesses, graph or oracle index of the corpora existed.
> What was looked at before: the source of PR #793, and the names, commits and line counts of the
> corpora.

## Question

`blast_radius` of the new store (PR #793, ADR `the-database-is-the-engine` step 3) puts calls that
the resolver could not decide in `possible_callers`, "the fewest choices first", at most 200 rows.
A method has one candidate set per rule and name, so within the list of one symbol most rows should
have the same `choices`. The order then falls to the path of the caller, which says nothing.

**Does an order by evidence that the store already has put the true callers into the first 20 rows
more often than the order of #793, by at least 0.15 of recall?** It can come back no: the current
order may already be good enough, or the name of the owner type may not separate the callers.

## Decision and decider

Mark, before step 5 of the ADR puts these tools behind `eg serve`.

- **Yes (pursue):** order `possible_callers` by evidence. A small change in `radius.rs`, before step 5.
- **No (kill):** keep the order of #793 and do not spend on ranking. Correct the claim that the
  best guesses come first, if the measured order is no better than chance.

This is not an architectural commitment: rows, counts and the store layout stay as they are.

## Arms (all over the same uncut rows, from the code of #793 at 7050473)

1. **Incumbent:** the order of #793: `choices`, then path, name, key of the caller.
2. **Challenger, one order, fixed now.** `O` is the owner of the target: the part of its qualified
   name before the last `::`, its last segment, generics removed. Tiers, the first that holds:
   0. the source of the caller has `O` as a whole identifier;
   1. the caller is in the file of the target;
   2. the file of the caller has `O` as a whole identifier;
   3. the caller is in the same crate (nearest directory above with a `Cargo.toml`);
   4. any other.
   Ties: the incumbent order. If the target has no owner, tiers 0 and 2 never hold.
3. **Chance control:** the expected value of a uniformly random order (closed form).

No tuning: if the first look at the data suggests a better order, it is a new charter.

## Oracle and population

rust-analyzer 1.95.0 SCIP, with the judged-code definitions of `PREREG-v2.md` of the CALLS assay
(issues #589, #667): a judged function holds one unique `().` definition. A true caller of T is a
judged function with a type-checked call of T.

A **target** is a judged function or method with more than 20 uncut `possible_callers` rows, at
least one of them a true caller. Rows whose caller is not judged keep their place in the order and
count as not true, for every arm.

**Metric:** `R20(T)` = true callers in the first 20 rows / min(20, true callers in the list).
Per corpus: the mean over its targets. Pooled: the mean over corpora of those means, so that a
large corpus does not decide alone.

## Lines (they do not move)

- **PURSUE** iff all hold: pooled `R20` of the challenger ≥ 0.60; pooled gain over the incumbent
  ≥ 0.15; the gain in the worst corpus ≥ 0.05; the 95% lower bound of the pooled gain > 0.05
  (bootstrap, 2,000 draws, seed 1, targets drawn in clusters of the same short name per corpus,
  because they share their callers).
- **KILL** iff any holds: pooled gain < 0.05; the gain in any corpus < -0.05; pooled `R20` of the
  challenger < 0.40.
- **UNDETERMINED** otherwise, or when the gate fails.

**Validity gate.** A corpus counts iff ≥ 80% of its oracle call occurrences are judged and it has
≥ 20 targets. At least 4 corpora must count.

## Riskiest assumption first

That the incumbent leaves something to gain. Reported first: `R20` of the incumbent against chance.

## Conditions

- Corpora, all cloned, none scanned for this assay: egregore at 7050473 (what the fleet serves; the
  one representative corpus), rust-lang/regex fde4946, clap-rs/clap 275db34e, BurntSushi/jiff
  91ca39d, hyperium/h2 39a3c7c, toml-rs/toml 8868c40. regex and clap were used in the CALLS assay;
  the other four are new. Worst cases: clap (macros, many builders), jiff (many same-named methods).
- If rust-analyzer runs out of memory on egregore (15 GB here), the corpus does not count, and the
  report says so in its verdict.
- 4 cores, Linux, a cloud container. The arms are deterministic. The dump is made twice and must
  be byte-identical.

## Secondary (reported, never part of the verdict)

`R10`, `R50`, `R200`; the share of targets whose order the incumbent decides by path alone; the
share of targets that the challenger makes worse; each tier alone; the length of the lists.

## Containment, budget, time box

One session (≤ 1 day). No paid spend. Stores only in temporary directories. No model loaded.
Branch `claude/project-thread-d7b5wq`, no pull request. The report is an issue.

## Prior art

- Internal: #589 and #667 measured the precision of `resolved` edges, not the order of guesses.
  #748: Mark decided that no guess is dropped, so this only orders them. #716/#725 settled bare
  calls to the own module. No issue, ADR or run measured the order of #793.
- External: Sourcegraph narrows search-based candidates by file extension and imports, with no
  recall figure (https://sourcegraph.com/docs/code-navigation/search-based-code-navigation).
  AutoPruner (https://arxiv.org/abs/2209.03230) prunes false call edges with a trained model, up to
  13% better F-measure than baselines, on graphs of static analysis tools. Neither answers this for
  name-only candidates in Rust.
