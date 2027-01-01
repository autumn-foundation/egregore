# Semantic Code Search Guidance

## When to Use `eg query semantic`

Use semantic search when you need to find code by **meaning** rather than by exact names — when you know the concept but not the symbol or file name.

## What the command does

`eg query semantic "<query>" --data-dir .egregore` ranks the vectors of the code by how near they
are to that of the query. Without more, it makes them for the answer with one small code model,
`minishlab/blink-code-16M-int8`. The first call downloads it (18 MB). Later calls use no network.
[`eg embed`](embed.md) keeps the vectors in the store, and there you can choose another model
([lanes.md](../schema/lanes.md#search-by-meaning)).

The rows are **retrieval leads, not proof**. Each one carries a `record_id`, `score`,
`repo_relative_path` and `span`, and the fields of its confidence (`confidence_band`,
`selection_threshold`, `selection_basis`).

Every non-empty answer has a top-level **confidence verdict** (`confident` | `weak` | `abstain`),
from the score of the best row: `confident` at `>= 0.50`, `weak` in `[0.37, 0.50)`, `abstain` below
`0.37`. `weak` means that the rows are unverified leads, and `abstain` that there is no signal to
trust. These bars are those of the default model; for another one the verdict is `uncalibrated`.
The rows are still returned, and never silently dropped. See the "Confidence
verdicts" section of [`query.md`](query.md).

For many agents at the same time, [`eg serve --embed`](serve.md) keeps the vectors in the store and
answers with the tool `search_code`.

The checked-in corpus and the `eg eval-semantic` top-3 recall gate measure the quality of the
retrieval (issue #58). The verdict judges one answer.

### Good use cases

- **Concept terms absent from symbol names**: "where does the tool measure similarity between code versions" finds `cosine_distance` even though "measure similarity" appears nowhere in the function name.
- **Synonym-heavy queries**: "storage backend write path" finds the adapter module even though the code says "ingest" and "sink".
- **File-level architecture questions**: "which module defines the graph intermediate representation" finds `src/ir.rs` without knowing to look for `GraphRecord`.
- **Error-handling paths**: "what error is returned when the embedded store does not exist" finds the validation function without knowing its exact name.
- **Persistence and query paths**: "how to read a store while another process writes to it" finds the private copy even when you do not know the method name.

### When `rg` or `eg query symbol` is the better tool

Use `rg` (ripgrep) or `git grep` when:

- You **know the exact identifier** — `rg find_similar_by_embedding` is faster and more precise than semantic search for an exact method name.
- You need **all call sites** — semantic search returns conceptually similar records, not every occurrence.
- You are **verifying correctness** — `rg` gives you the literal text, not a ranked approximation.
- The **keyword is unambiguous** — if `rg tombstone` returns exactly what you need, use it.

Use `eg query symbol <name>` when:

- You know the symbol name and want the graph record handle and provenance.
- You need the span (line range) for a specific function or struct.

Use `eg query file <path>` when:

- You know the file and want every symbol it defines, with record handles — a structural listing, not a ranked approximation.

## Natural-language → evidence-backed context (`eg query semantic-context`, issue #90)

`eg query semantic` *locates* code by meaning but returns only ranked leads.
`eg query context <NAME>` *contextualizes* code but needs a symbol name you
already know — and it cannot start from a file-typed hit. `eg query
semantic-context` bridges the two: one read-only call takes a natural-language
query and returns, per top-N match, the stable record ID, the repo-relative
file/span handle, the relevance score, **and** the same five trust-separated
context sections produced by `eg query context` (`source_facts`,
`observations`, `project_state`, `artifacts`, `verification_evidence`, plus
`topology_edges` and `unresolved`).

> **Policy (issue #169):** policy is **not folded** into this lane. The #169
> fold is anchored to a single identity; the bridge returns many leads per
> query, and policy stays out of per-lead rows until a per-lead anchoring
> contract exists. To see the policy governing one lead, call
> `eg query context <NAME>` on its symbol — see
> [`policy-context.md`](policy-context.md) for the lane matrix.

### Shortest workflow

```sh
# one-time: build a store
eg init . --data-dir .egregore

# ask a question; get cited context for the top matches in one call
eg query semantic-context "where does the tool measure similarity between code versions" --data-dir .egregore
```

Useful flags:

- `--limit N` — number of matches to expand (bounded; **default 5**, smaller
  than `eg query semantic` because each match expands to a full context bundle).
- `--min-score F` — relevance floor in `[0.0, 1.0]` (**default 0.0**). Matches
  scoring below it are dropped; when *no* match clears the floor the command
  prints `{"ok":false,"error":{"code":"no_match",...}}` to stdout and exits `2`
  — never an empty success or a hallucinated fallback. This floor only gates the
  no-match diagnostic; it does **not** re-tune relevance (that is issue #58).

### How file vs symbol matches differ

Each match carries a `match_kind`:

- `symbol` — anchored on a `Symbol` node; `source_facts` include the symbol and
  its co-located file.
- `file` — anchored on a `File` node (no symbol name). File matches are
  first-class: the file plus the symbols it **defines** are seeded into
  `source_facts`, and observations / artifacts / verification attached to those
  are returned rather than the match being dropped.
- `other` — any other embeddable node kind.

When a match name resolves to more than one live symbol, `ambiguous` is `true`
and `candidate_record_ids` lists **every** candidate — the workflow surfaces the
ambiguity instead of silently picking one.

Every returned row carries a stable record ID and a citable handle; rows whose
evidence link has no resolvable target are surfaced under `unresolved` rather
than emitting uncited prose. The five context sections carry the same fields as
`eg query context` — including agent-facing summary text, observation text, and
`OutputHandle` inline content bounded by the ingest-time 16 KiB ceiling and
redaction policies applied at ingest. The answer is read-only and deterministic:
identical queries against an unchanged store return byte-identical matches,
sections, and ordering.

### When to use which tool

| You want… | Use |
|---|---|
| Code **and** what's known about it, from a vague question | **`eg query semantic-context`** |
| Just *locate* code by meaning (ranked leads, no context) | `eg query semantic` |
| Context when you **already know the symbol name** | `eg query context <NAME>` |
| Blast radius of a change from a known symbol | change-impact (issue #76) |
| Everything under a subsystem path prefix | subsystem scope (issue #83) |
| An exact identifier or all literal occurrences | `rg` / `git grep`, then read |
| Interactive navigation from a cursor in an editor | rust-analyzer / LSP |

`eg query semantic-context` is the right default when you do **not** know where
something lives and you want the cited context bundle, not just a location, and
not the whole file. It consumes the existing semantic ranking and symbol-context
contracts; it adds no new domain, schema, model, or LLM-generated answer.

## How to Run the Relevance Corpus

### Prerequisites

1. Build the store:
   ```
   cargo run -- init . --data-dir .egregore
   ```
   The model is downloaded from Hugging Face on first use and cached.

2. Run the evaluation against the checked-in corpus:
   ```
   cargo run -- eval-semantic corpus/semantic_relevance_corpus.json --data-dir .egregore
   ```

### Interpreting results

The report shows per-query results (HIT@1, HIT@3, or MISS) and aggregate metrics:

- **Top-1 accuracy**: fraction of labeled queries where the expected target appeared at rank 1.
- **Top-3 recall**: fraction of labeled queries where the expected target appeared in the top 3 results. The success threshold is **80%**.
- **Mean reciprocal rank (MRR)**: average of 1/rank for each hit (higher = better).
- **False-positive count**: number of ambiguous queries that returned any result (these have no correct answer; results are retrieval risk, not retrieval success).

If top-3 recall drops below 80%, the command exits 1 with a diagnostic listing the missed query IDs and observed top results.

### Boring substitute comparison

The corpus records an `rg_substitute` formulation for every labeled query. The `rg_can_answer_semantic_intent` field states whether `rg` can retrieve the expected target for that query. Most concept-absent and synonym-heavy queries cannot be answered by `rg` without prior knowledge of the identifier — that is where semantic search provides value.

To run the `rg` baseline manually:
```sh
rg '<keyword>' --type rust   # compare against the semantic result
```

## Important Caveats

**Semantic similarity is a retrieval lead, not verification evidence.**

A high similarity score means the embedding model judged the query text and the candidate text to be semantically close. It does **not** prove:

- That the retrieved file or symbol is correct for your task.
- That the code does what you expect.
- That the behaviour is unchanged since the last scan.

Always confirm retrieved handles using `eg query context <symbol>` or by reading the source directly. Use `eg query symbol` for exact navigation and verification evidence from `eg query context` for trust-separated facts.

### Ordering is a stable contract (issue #199)

Row order is deterministic, not a ranking accident: every semantic answer is
sorted by score descending, then `record_id` ascending — a total order, so no
two distinct records ever swap positions across runs. The sort is applied to
the full candidate pool *before* the `--limit` cut. Re-running the identical query
against an unchanged store yields byte-identical ordered rows
(`record_id`, `score`, span). This governs **order stability, not ranking quality** (calibrated
separately under #58/#106): a model change is still expected to change
scores. Full contract: [Result ordering contract](query.md#result-ordering-contract-issue-199).

## Corpus File

The relevance corpus lives at `corpus/semantic_relevance_corpus.json`. It contains 30 natural-language queries across six classes:

| Class | Description |
|---|---|
| `concept_absent` | Concept terms absent from the symbol name |
| `synonym_heavy` | Queries using different vocabulary than the code |
| `architecture` | File-level architectural questions |
| `error_handling` | Error-handling and failure-path queries |
| `persistence_query` | Database, ingest, and query-path questions |
| `ambiguous` | No clear correct answer (false-positive risk) |

The 27 labeled queries each have one or more reviewed expected targets as repo-relative file paths and optional symbol names. The 5 ambiguous queries represent concepts not present in the codebase (no authentication, no HTTP router, no GUI) — they are used to measure the false-positive rate.
