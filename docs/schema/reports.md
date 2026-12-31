# Reports in the store

A report is what a person, an agent or a running program says: a task, a review,
a check, a claim, a post, an error or a span. `src/engine/extract` writes
them to [the store](store.md), for the feeds of `eg serve` and for `eg ingest`.

## The feeds

`engine::extract::feeds` has one function per feed. A bad line fails the
whole batch, and nothing is written.

| Feed | Function | Format |
|---|---|---|
| Code | `Extractor::scan`, `Extractor::replay` | [extractor.md](extractor.md) |
| Issues, pull requests, reviews | `feeds::github` | [import-github.md](import-github.md) |
| Local tasks | `feeds::project` | [local-project-jsonl.md](local-project-jsonl.md) |
| Runs of agents | `feeds::runs` | [littleguy-run.md](littleguy-run.md) |
| Board posts | `feeds::board` | [board-post.md](board-post.md) |
| Logs | `feeds::logs` | [log-graph.md](log-graph.md) |
| Spans | `feeds::spans` | [span-rollup.md](span-rollup.md) |

- The same batch again writes nothing.
  A project file holds every state of a task. When it comes again, a state
  that the store already knows does not come back.
- In a batch, the last record about a node counts, also when it is a deletion.
- A large batch takes several transactions. A batch that stops half way leaves
  what it wrote, and the same batch again adds the rest.
- A feed can name what no other feed has sent yet. That link is left out, and the
  answer lists it. An agent that names something unknown gets an error, and
  nothing is written.

## Where each record goes

| Record | The store |
|---|---|
| `Task`, `GitHubIssue`, `PR` | `Task`, with its `handle` (`owner/repo#12`) and `url` |
| `AcceptanceCriterion` | `Criterion`, contained by its `Task` |
| `Review`, and each change of one | `Review` |
| `Verification` and the other proofs | `Check` |
| `CommandEvidence` | `Check` of that `kind`. An agent gave its exit code, so no claim can cite it as verification |
| Another proof whose ID starts with `agent_memory:`, such as a command in a transcript | `Note`, with its `kind`. Only the agent says that it ran, so no claim can cite it as verification |
| `AgentRun` and its tool calls | `Run`, with the calls in `tools` |
| `Observation`, `Decision`, `Failure` | The same names. They are claims of their `author` |
| A board post | `Post`. It is not an `Observation`, so it is never read as a claim |
| `ErrorSignature` | `ErrorSignature`, and a `Frame` for each place of its backtrace that is not in a library |
| `LogOccurrenceBucket` | `ErrorHour`, contained by its `ErrorSignature` |
| `SpanSignature` | `SpanSignature` |
| `SpanBucket` | A row in the `spans` of a `SpanHour` |
| `Agent`, `AgentSession`, `AgentTurn`, `ExternalLink`, `ExternalIdentity`, `LogSource` | Properties of what has them |
| `LogEvent` | Kept by the `ErrorHour` of its log |
| Another kind, such as `Artifact`, `Preference`, `Retraction` or `PromoteCandidate` | `Note`, with its `kind` |

- `ABOUT` goes from a report to the code, commit or report that it is about.
  `relation` has the names of the edges of a record, such as `FAILED_ON`. It stays when the code
  is deleted, because the claim was made. A `Note` has none: its links are only in the
  records that it and the other report keep.
- A report says all of its links each time. A link that it no longer says ends.
- A key is the start of the hash in the record ID of `eg`.
- The time of a report is when it happened, not when it came. An error whose line
  has no time is the exception. See the next section.

## Errors without a time

A panic of Rust never has a time, also when the line before it has one. Such an
error gets the time when its log came, to the second, as with `eg scan-logs`.

- The same log again keeps the time when it came first, so it writes nothing.
  `feeds::logs` finds that time in the store: it is the moment in the hours of
  the error that the log does not say.
- The name of a log is the hash of its text. So a second panic with exactly the
  same text, sent as a log of its own, does not count. Send it with a line that
  has a time.
- An earlier version stored these errors under 1970. When such a log comes again,
  its hour of 1970 is deleted, and the error gets the hour in which the store
  learned of it. The `since` of its `ErrorSignature` stays in 1970, because the
  versions of a node only go forward.

## The records of a report

The properties of a report are what a query asks for. The lanes of `eg query` show each
field of a record, and the session, the turns and the calls around it. A node takes about
4 KB, so those records are not nodes. Each report keeps them in its `record` property,
packed: its own record first, then its links and the parts that belong to it
(`src/engine/extract/reports/kept.rs`).

- A part goes with each report that names it, such as the session of ten claims. A part
  that names a report, such as a call of a run, goes with that report.
- A part or a link that belongs to no report of its batch is a `Note`.
- What a log says about a kind of error goes with the hour of that log. The next log does
  not push it out.
- A feed that sends a report again, with no change but the time of the import, writes
  nothing. A signature keeps its first record, because its hours say the rest.
- `engine::records::reports` reads them all. When several reports have a part, the latest
  one counts. A row of a `SpanHour` becomes a `SpanBucket` again.

## Errors and spans find their code late

A log can come before the code that it names. So an error or a span has a place,
and a question finds the code there, at the commit that ran when the store has
it. No pass has to run after a feed.

- `ErrorSignature -MENTIONS-> Frame`. A `Frame` has a `file` with a `line`, or
  the whole name in `module` and the function that it ends with in `function`.
  Errors with the same place share it. A name finds its code by the rules in
  `docs/cli/resolve-frames.md`, "Names without a line".
- A `SpanSignature` has the same properties for its one place.

## Hours of spans

A `SpanHour` is one hour of one revision of a service. It holds the numbers of
each kind of span in one packed property, by the key of the `SpanSignature`.

A node for each kind of span and hour took about 4 KB, and a fleet makes
thousands each day. On 2026-12-28, 24,000 of them took about 86 MB more than the
same data in hours of a service.

An hour can come in several parts. Each part adds its kinds of span, and one that
comes again replaces its numbers.

A batch can delete an hour of a kind of span that it also has. A deletion that
comes in a later batch finds nothing, because the row has no ID of its own. No feed
sends one.
