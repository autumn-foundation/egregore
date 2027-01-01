# One Build for Every Mutant

## Status

Proposed, with `eg mutants`. 2027-01-01.

## Context

A mutant is a small break of the code, made to see whether a test notices it.
People who change this repository have done that by hand: break a line, build, run,
put it back. In this repository a build takes minutes, so it is done for a few
lines and not for most.

The usual tools work the same way, one build for each mutant. Egregore knows which
lines a change adds, which function they are in, and which tests call it. It does
not build or run code, and it should stay so.

## Decision

1. **`eg mutants` writes a patch, and the caller runs it.** The patch holds every
   mutant of the change. An environment variable that the tests read at run time
   switches one on. There is one build, whatever the number of mutants.
2. **A mutant must type-check by its form.** One that does not compile stops all of
   the others. So no mutant needs the type of an expression: it joins a `bool` to a
   `bool`, repeats what is there, or leaves out a statement. Breaks that need a
   type, such as another return value, are not offered.
3. **The patch only adds text, and no line breaks.** Lines keep their numbers, so
   places in panics, in test output and in the answer agree.
4. **A mutant says when it ran.** Without that, a mutant in code that no test
   reaches looks the same as one that the tests do not check.
5. **Nothing about mutants goes into the graph.** What a test run found is for the
   caller. If it is ever stored, it is verification evidence, with a contract of
   its own.

## Consequences

- The 26,487 mutants of `src/` on the day of this decision compile in one build.
- A removed call can still fail the borrow checker, when the call ended a borrow.
  `drop` and `forget` are left alone for that reason. `--skip` leaves out any other.
- The broken code is slower, because each place reads a switch.
- A lint that is set to `deny` can refuse the patch. The documented loop caps lints.
