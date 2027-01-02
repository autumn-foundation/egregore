# Problems Only the Merge Has

## Status

Proposed, with `eg collide`. 2027-01-02.

## Context

Many branches of this repository are open at once, and each one is tested against the
trunk of the moment it was pushed. On 2026-12-23 two of them, #694 and #698, were green and
merged without a conflict, and trunk did not compile: one added a field to `HistoryReadPlan`,
the other a second place that builds one. Four times two branches also took the same ADR
number.

A merge queue finds such breaks by building each merge. That costs a full CI run per merge and
finds them late. Nobody builds every pair of open branches.

To check a merge without a compiler, one must say which names are wrong. Egregore's call graph
leaves thousands of names of a healthy tree unresolved, because they come from other crates or
need types. A check of one tree is therefore mostly noise.

## Decision

1. **Nothing is judged alone.** The same rough check runs over both branches and over their
   merge. Only a problem of the merge that neither branch has is told. What the check does
   not understand is there on a branch too, and falls out.
2. **A problem with a name has no place.** When either branch uses `insert` with two arguments
   and declares no such function, that `insert` is from elsewhere, and no other use of it is
   told. This replaces a list of the standard library.
3. **A name fits when any declaration of it fits.** No types are looked up. This misses breaks
   behind common names and makes few false ones, which is the better side for a list that
   asks a person to act.
4. **Git makes the merge**, with `git merge-tree`, in an empty repository that borrows the
   objects. So renames and neighbouring edits are handled as in the real merge. The empty
   repository has no configuration and no attributes, so no merge driver can run.
5. **A conflict is told and not judged.** The items of such a file count as they are on
   either side.
6. **The facts of a file depend on its text alone** and are kept by object ID. Branches share
   nearly all files, so ten branches cost little more than two.
7. **Nothing goes into the graph.** Only the cited files are scanned, for the record IDs.

## Evidence

- All 488 merges in the history of this repository on that day: 3 of the clean ones have a
  row, and each of the three was repaired in a later commit: a `match` without the span kinds,
  a call of `write_repository_history_jsonl` without its new argument, and the literal above.
- 123 random pairs of pull requests with near numbers: no row.
- The open pull requests of that day: one row. #926 adds a variant to `Step`, and trunk has a
  new `match` on it in a test, without an arm for the rest. #926 was green. Read in the
  source, not built: Git also sees a conflict in another file there.

## Consequences

- A count of zero is weak. The command says so, and it does not replace the build of a merge.
- Each language needs a reader of its own. Python and TypeScript would give fewer kinds.
- `same_value` and `number_taken` are wrong merges that build. No compiler finds them.
