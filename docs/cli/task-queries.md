# eg query task

Retrieve evidence-backed context for a task starting from a task ID or source handle.

## Synopsis

```text
eg query task <ID_OR_HANDLE> --graph <PATH> [--at-head | --all-history]
eg query task <ID_OR_HANDLE> --data-dir <DIR> [--daemon] [--at-head | --all-history]
```

This command accepts either:
- `--graph <PATH>` — read from a JSONL file.
- `--data-dir <DIR>` — read from an embedded AletheiaDB store.

Additionally, when using `--data-dir`, you can specify `--daemon` to query through a running local Egregore daemon.

## Handle Resolution

The `<ID_OR_HANDLE>` argument can be in any of the following supported formats:

1. **Canonical ID**: e.g., `project:v1:72c88f...` (prefix `project:` followed by `v` + version + 64-hex SHA)
2. **GitHub Issue/PR URL**: e.g., `https://github.com/madmax983/egregore/issues/48`
3. **GitHub Issue/PR Short Handle**: e.g., `madmax983/egregore#48`
4. **Local JSONL task handle**: e.g., `path/to/tasks.jsonl:1`

If the handle resolves to multiple distinct task IDs in the database, the command fails with stable exit code `1` and prints an `Ambiguous` JSON error.

If the handle format is unrecognized, the command fails with stable exit code `1` and prints an `Unsupported` JSON error.

## Cited code over a history store

A `scan-history` or `eg init` store holds a symbol once per commit. By default
`source_facts` lists each cited record once, as it is at its repository's
`HEAD` (issue #767). Code that the current code no longer has stays in the
section after the live rows, marked with `"status": "deleted"` and the
`deletion` object of [`eg query symbol`](query.md):

```json
{
  "record_id": "codegraph:v7:9e7ca51...",
  "kind": "Symbol",
  "trust": "source_derived",
  "name": "gone",
  "repo_relative_path": "a.rs",
  "git_commit": "9e7ca51...",
  "status": "deleted",
  "deletion": {
    "basis": "commit",
    "deleted_in_commit": "f5afde9...",
    "deleted_at": "2026-01-02T00:00:00Z",
    "note": "removed by deleted_in_commit; the row shows the last recorded version before removal"
  }
}
```

- `deletion.basis` is `commit`, `refresh` (`eg refresh` found it gone from the
  working tree) or `absent_at_head`. It applies to files, modules and imports
  as well as symbols.
- `--all-history` lists every commit's version of each cited record and marks
  none. `--at-head` asks for the default. Together they are refused with
  `unsupported_combination` (exit `1`).
- The envelope discloses `corpus_mode`, `corpus_mode_source` and
  `corpus_disclaimer`, as [corpus-modes.md](corpus-modes.md) says. They
  describe `source_facts`; the flags change no other section.
- `--max-commits` and `--commits-since` need `--all-history`: the default reads
  the head view, which rebuilds no past commit.
- Code of a repository that `eg forget-repo` evicted is never listed.

## Exit Codes

| Code | Meaning |
|------|---------|
| `0` | Success. Structured JSON printed to stdout. |
| `1` | Unsupported or Ambiguous handle format. Diagnostic JSON printed to stderr. Also contradicting corpus flags, with the diagnostic on stdout. |
| `2` | Task not found / no match. Standard no_match envelope printed to stdout. |

## JSON Output Structure

The output is a structured JSON envelope containing 9 context sections, sorted deterministically by stable ID:

* **`tasks`**: The queried `Task` node(s), including historical versions.
* **`acceptance_criteria`**: `AcceptanceCriterion` nodes owned by the Task. Verified acceptance criteria (status `verified`) will carry/inline their closing verification record under the `verification_record` field.
* **`source_facts`**: Code-graph files or symbols linked to the task: live rows, then deleted ones, each sorted by ID. See [Cited code over a history store](#cited-code-over-a-history-store).
* **`observations`**: Subjective agent-authored claims and failure records referencing the task. Holds `Observation` and `Failure` records only — never `Decision` records.
* **`decisions`**: Agent-authored `Decision` nodes referencing the task, each carrying `decision_text` and `rationale_summary` plus `record_id`, `confidence` (when present), a provenance handle, and resolved `EXPLAINS_CHANGE` / `REFERENCES_TASK` evidence handles. Trust contract: decisions are agent-authored and evidence-backed, but they are deliberate judgments — never deterministic source truth. Treat the rationale as a claim to verify before reusing, not a fact to cite.
* **`artifacts`**: `Artifact`, `PatchArtifact`, or `FileEdit` nodes linked to the task.
* **`verification_evidence`**: `Verification` or `CommandRun` nodes validating the task or closing its criteria.
* **`external_links`**: `ExternalLink` nodes referencing source issues.
* **`unresolved`**: Missing evidence link targets.

### Example Success Output

```json
{
  "ok": true,
  "task_id": "project:v1:10a45b6...",
  "corpus_mode": "head_anchored",
  "corpus_mode_source": "default",
  "corpus_disclaimer": "Corpus: records current at each repository's stamped HEAD commit ...",
  "tasks": [
    {
      "record_id": "project:v1:10a45b6...",
      "kind": "Task",
      "summary": "Task #48 implementation",
      "title": "Implement task evidence query"
    }
  ],
  "acceptance_criteria": [
    {
      "record_id": "project:v1:30bcf9e...",
      "kind": "AcceptanceCriterion",
      "summary": "AC 1: JSON output",
      "status": "verified",
      "verification_record": {
        "record_id": "verification:v1:40fed8a...",
        "kind": "Verification",
        "status": "pass",
        "verification_kind": "command_run",
        "summary": "Verification pass"
      }
    }
  ],
  "source_facts": [
    {
      "record_id": "codegraph:v1:50ef8ad...",
      "kind": "File",
      "repo_relative_path": "src/query.rs"
    }
  ],
  "observations": [],
  "artifacts": [],
  "verification_evidence": [],
  "external_links": [
    {
      "record_id": "codegraph:v1:98abc12...",
      "kind": "ExternalLink",
      "summary": "GitHub Issue #48 Link"
    }
  ],
  "unresolved": []
}
```

### Example Ambiguous Handle Error (exit code 1)

```json
{"Ambiguous":{"handle":"madmax983/egregore#48","candidates":["project:v1:abc...","project:v1:def..."]}}
```

### Example Unsupported Handle Error (exit code 1)

```json
{"Unsupported":{"handle":"some_bad_format","message":"handle format is not recognized. Supported formats: canonical ID, GitHub URL, GitHub short handle (owner/repo#num), local JSONL handle (path.jsonl:local_id)"}}
```

### Example No Match (exit code 2)

```json
{
  "ok": false,
  "error": {
    "code": "no_match",
    "task_id": "https://github.com/madmax983/egregore/issues/999"
  }
}
```

## Store-wide counterpart

These lanes answer for **one task you already named**. For the store-wide
acceptance-criterion proof-gap census — which criteria across all imported work
are actually closed by passing evidence, and which tasks are marked done while
owning unproven criteria — see
[`docs/cli/criteria-coverage.md`](criteria-coverage.md). It is the report that
tells you *which* tasks are worth drilling into here.
