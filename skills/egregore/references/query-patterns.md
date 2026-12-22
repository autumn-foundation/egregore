# Egregore Query Patterns

Recipes for common agent and developer tasks using egregore's structural and semantic query surfaces.

## Impact Analysis — "What breaks if I change X?"

Before refactoring a function or changing a public API:

```powershell
# 1. Find the symbol's stable record ID and location
egregore query symbol daemon::handle_query --data-dir .egregore --format json

# 2. Who calls or references it directly? (raise --max-depth for indirect callers)
egregore query transitive-callers daemon::handle_query --max-depth 1 --data-dir .egregore --format text

# 3. What does it call, and which types and constants does it use?
egregore query deps daemon::handle_query --data-dir .egregore --format text
```

Reading results:
- **Callers** = scope of breakage if the signature changes
- **Callees** = what your refactor must preserve behavior for
- **References** = constants, types, and error constructors your implementation depends on (non-call code uses)
- **`resolution=ambiguous`** = the name matched several definitions; open the call site before you rely on it

---

## Refactoring Safety Check

Before starting a refactor, establish the full contact surface:

```powershell
# Which files import the target module? (`use` lines only; a full-path call
# such as crate::daemon::f() shows up in transitive-callers instead)
egregore query who-imports crate::daemon --data-dir .egregore --format text

# All symbols the module defines (the public API)
egregore query file src/daemon.rs --data-dir .egregore --format text

# Semantic neighbors (related concepts that might need updating too)
egregore query semantic "daemon request handling" --data-dir .egregore-semantic --format text --limit 15
```

Combine structural (exact imports/callers) with semantic (related concepts) to avoid missing implicit dependencies.

---

## Semantic Discovery — "Where is X handled?"

When exploring an unfamiliar codebase without knowing the symbol names:

```powershell
# Find rate limiting / throttling code
egregore query semantic "rate limiting request throttling" --data-dir .egregore-semantic --format text

# Find error recovery / retry logic
egregore query semantic "retry backoff error recovery" --data-dir .egregore-semantic --format text

# Find authentication / authorization
egregore query semantic "authentication token verification" --data-dir .egregore-semantic --format text

# Find database write path
egregore query semantic "persist write commit transaction" --data-dir .egregore-semantic --format text
```

Once you have candidate symbol names from semantic search, use `query symbol` for exact location and `query file` to see their siblings.

---

## Architecture Exploration — "How is this codebase structured?"

```powershell
# See the directories, files and entry points
egregore query orient --data-dir .egregore --format text

# See what the crate root defines
egregore query file src/lib.rs --data-dir .egregore --format text

# Find the public API (Rust): traits, types and functions, each with its `kind`
egregore query public-api --data-dir .egregore

# Find all error types
egregore query semantic "error type definition" --data-dir .egregore-semantic --format text --limit 10
```

---

## Cross-Commit Comparison — "How did X change?"

Requires a store with history, which `egregore init` builds. `--at` and `deltas` take a SHA, so let Git resolve `HEAD~5`.

```powershell
# What did this symbol look like 5 commits ago?
egregore query symbol daemon::handle_query --data-dir .egregore --at $(git rev-parse HEAD~5)

# What does it look like now?
egregore query symbol daemon::handle_query --data-dir .egregore --at $(git rev-parse HEAD)

# Which symbols and files changed over those 5 commits?
egregore query deltas $(git rev-parse HEAD~5) $(git rev-parse HEAD) --data-dir .egregore
```

---

## Token-Efficient Agent Context

Rather than loading whole files, build targeted context from the graph:

```powershell
# Get the location of the function you care about
egregore query symbol my::module::target_fn --data-dir .egregore --format json
# → { "repo_relative_path": "src/module.rs", "span": { "start_line": 142, "end_line": 178 } }

# Read only those lines
# (pass start_line/end_line to Read tool with offset/limit)
```

This pattern gives an agent precise, bounded context (36 lines) instead of an entire module (400+ lines). Combine with the callers list from impact analysis to build a minimal but complete picture of a change.

---

## Keeping the Index Fresh

Egregore is snapshot-based — refresh the store when code changes. Do not re-run `scan` + `ingest` for this: an ingest only adds, so renamed and deleted code keeps answering as live.

Suggested triggers:
- After a branch merge or large PR
- Before starting a non-trivial refactor
- After any change to a module's public API

```powershell
# Structural store: changed files, deletions and new commits (~seconds)
egregore refresh . --data-dir .egregore

# Semantic store: also re-embeds what changed (loads the model from cache)
egregore refresh . --data-dir .egregore-semantic --embed
```

For CI integration, run `egregore init . --data-dir .egregore --no-embed` on every PR and store the result as an artifact. Semantic ingest on merge to trunk.

---

## Gitignore

Keep the stores, their runtime directories and the graphs' `.idx` sidecars out of version control:

```gitignore
.egregore*/
graph.jsonl*
history.graph.jsonl*
```

The JSONL files and the stores are fully reproducible from the repo.
