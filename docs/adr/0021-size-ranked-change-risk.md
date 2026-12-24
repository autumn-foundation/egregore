# ADR 0021: A Change's Risk Score Is Its Size, Ranked Against Past Changes

## Status

Accepted, 2026-12-24.

## Context

We want one command that says how closely to review a change. It serves a
person who reads pull requests, and an agent that checks its own patch.

Published work builds such scores from many inputs: size, file history, author
history, dependencies and ownership. We tested what carries weight here, on 352
merged pull requests of this repository. A pull request counted as buggy when a
later fix changed lines it had added (60 of them did).

- **Production lines added** ranked buggy above clean 77% of the time (AUC 0.77).
- **More inputs made it worse.** A model retrained as it moved through time
  scored 0.80 on size alone, 0.77 with graph inputs and 0.74 with everything.
- **Caller counts said nothing.** Among pull requests of the same size, the
  number of callers was close to a coin toss under three ways to label a bug.
- **Broad path rules flag too much.** Rules over whole directories marked 39% of
  pull requests.

The label has a known weakness: a large change has more lines for a later fix to
touch. Blaming random lines in place of the fixed ones gives size the same AUC.
So the backtest supports size as a review priority. It does not show that size
causes bugs, and it cannot give a probability.

## Decision

1. **The score is a rank, not a prediction.** It is the share of past changes on
   the base branch that added fewer production lines, from 0 to 100. Fewer than
   20 past changes give no score.
2. **The graph explains and never scores.** It gives the changed functions and
   their callers, removed or changed public items, and the tests to run. Two of
   these raise the level to `elevated` as reasons that a reader can check.
3. **The level comes from four ordered rules.** `high`: a score of 90 or more, or
   a `high` rule. `unknown`: an input is missing. `elevated`: a score of 70 or
   more, a reason, or an `elevated` rule. `low`: everything else. A missing input
   never gives a lower level.
4. **The base judges the change.** Rules, scan scope and repository identity come
   from `egregore.toml` at the base commit. The base is scanned from Git objects,
   so nothing is checked out.
5. **It advises.** The exit code is 0 for every level.

## Consequences

- A small change to a dangerous place scores low unless a rule or a reason names
  it. Rules are where a repository writes down what it already knows.
- The score moves as the repository's habits move. A team that starts to merge
  larger changes will see the same change rank lower.
- Each run scans the base commit (about 25 seconds on this repository) unless
  `--graph` supplies a graph of it.
- The level rules are a function over a small finite input space. A unit test
  checks every input. That is an exhaustive test, not a Verus proof.
- A replay of 49 past pull requests gave the backtest's line counts for 48. The
  other one landed a 42,000-line corpus that the backtest left out, before
  `egregore.toml` existed to exclude it. The levels were 32 `low`, 15 `elevated`,
  1 `high` and 1 `unknown`. Seven of the 49 had been fixed later; two of
  those seven read `low`, so `low` is not a clean bill of health.
- Before a level may block a merge, it needs a record of its own: levels stored
  beside pull requests, then compared with the fixes that followed.
