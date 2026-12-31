# ADR: Low-Risk Pull Requests Merge Themselves

## Status

Proposed. A trial stamps the pull requests of littleguy and zerg. It merges
nothing. The owner of the fleet decides after two weeks.

## Context

Agents open more pull requests than one person can read. Many are small and
safe. `eg risk` (ADR 0021) ranks a change by its size, and the owner asked
whether a low answer could merge a green pull request by itself, but never one
about authentication, security and the like.

A replay of 230 merged pull requests in four repositories asked how often a
later fix changed the same lines within 14 days:

| Change | Fixed later |
| --- | --- |
| `low`, at most 200 production lines | 4 of 77 |
| `low`, more than 200 | 7 of 53 |
| Not `low` | 46 of 100 |

The score has two blind spots. It counts added lines only, so a change that
deletes a check scores 0. It also does not know what a change is about.

## Decision

`cargo xtask merge-trial` judges one pull request. It would merge only when
all of this is true:

- `eg risk` answers `low`.
- It adds at most the cap of the repository, 200 production lines.
- No category of the repository matches: access, security, data, build and
  release, agent instructions, new designs.
- It does not remove more tests than it adds.
- It is not mostly a deletion: more than 50 removed code lines, and more than
  twice what it adds.
- It comes from the repository itself and goes to the default branch.

A real merge also needs a clean review of the last commit and every check
green. The stamp does not judge those two.

**The rule is outside `eg`.** A category as a `[[risk.rule]]` would raise the
level itself. About half of all changes would become `elevated`, and the level
would tell a reviewer less. A new table in `egregore.toml` would also stop an
older `eg` from reading the file. So the categories are in
`.github/merge-trial.toml` of each repository, and one task here reads them.

**The change cannot relax the rule.** The workflow runs on
`pull_request_target`, so GitHub takes it from the default branch. The task
reads the categories from that branch too. It reads the change as Git objects
and never checks it out, builds it or runs it. A change of the categories is
under `.github/`, which always holds.

**A stamp is a commit status.** Its state is always `success`, and its text
says what would happen. A red check or a comment of a bot would wake the agent
that wrote the change, and spend one of its fix rounds. A fault of the trial
gives the text "No verdict" and a warning in the log.

**`eg` comes from the edge release for now.** Its checksum is checked against
the published one and written in each summary. A numbered release would let the
trial pin one build.

## Consequences

- In a replay of 120 merged changes of littleguy and zerg, 13 would have
  merged, and no later fix touched those 13. The sample is small.
- Words and paths miss some changes. A review with fresh eyes should also say
  whether a change touches a held category. It may only hold, never clear.
- Turning merges on needs a new decision and a new record: a token that starts
  the workflows of the default branch, required checks, and a clean review.
