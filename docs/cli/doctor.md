# `eg doctor` — Local Setup Preflight Report

`eg doctor` reports whether this machine is ready for a store and for a search by
meaning **before** agents rely on it. It is the first
command to run on a fresh machine or after a toolchain change.

```
eg doctor [PATH] [--out <path>] [--data-dir <path>] [--require-history] [--network] [--format json|text]
```

Exit **0** when all required checks pass. Exit **1** when any required check fails.

---

## Quick start

```sh
# Check the current directory (default PATH is ".")
eg doctor

# Check a specific repository
eg doctor /path/to/my-repo

# Require git-history readability (for scan-history workflows)
eg doctor . --require-history

# Human-readable output
eg doctor . --format text

# Optional: check Hugging Face network reachability
eg doctor . --network
```

---

## What it does not read

`eg doctor` is a **setup preflight**: it says whether the local machine has the tools and
permissions, and never reads a store. [`eg freshness`](freshness.md) and
[`eg inspect`](inspect.md) are about a store that is there.

---

## Flags

| Flag | Default | Effect |
|---|---|---|
| `PATH` | `.` | Repository path to inspect |
| `--out <path>` | `graph.jsonl` | Output JSONL path whose parent writability is probed |
| `--data-dir <path>` | `.egregore` | Data directory whose writability is probed |
| `--require-history` | off | Promote git-history readability from optional to required |
| `--network` | off | Perform one optional Hugging Face TCP reachability check |
| `--format json\|text` | `json` | Output format (JSON is the stable machine-readable contract) |

---

## Check matrix

| Check ID | Gate | Requirement | Pass condition |
|---|---|---|---|
| `repository_path` | structural | required | PATH is a directory `scan` can fully traverse — reuses `discover_source_files`, so an unreadable root **or descendant** directory fails it |
| `git_available` | structural | required | `git --version` succeeds |
| `git_history_readable` | structural | optional → **required** with `--require-history` | `git -C <PATH> log -1` succeeds |
| `output_path_writable` | structural | required | `--out` is a writable file target (the path itself if it exists, else its parent) |
| `data_dir_writable` | structural | required | `--data-dir` and its parent are writable. **Skipped** when the `embedded-aletheiadb` adapter is not compiled in |
| `embedded_store_openable` | structural | required | a command can open the store of `--data-dir` or make one there: the directory is a store, empty, or not there. A directory with other content fails, and so does one that an older `eg` made ([store-upgrade.md](store-upgrade.md)). **Skipped** as above |
| `hf_cache_location` | none (info) | optional | always Pass — reports resolved cache path |
| `embedding_model_identity` | none (info) | optional | always Pass — names the model, `minishlab/blink-code-16M-int8` |
| `embeddings_feature_enabled` | semantic | optional\* | this binary was built with the `embeddings` feature; **Warn** otherwise |
| `model_cache_present` | semantic | optional\* | the model is in the HF cache. **Warn** when it is not: the first search by meaning downloads it (18 MB). **Fail** when it is not and offline mode is on (`HF_HUB_OFFLINE`, `TRANSFORMERS_OFFLINE`) |
| `hf_cache_readable` | semantic | optional (warn) | HF cache directory is readable |
| `windows_symlink_support` | semantic | optional (warn) | non-Windows → **Skipped**; Windows + Developer Mode → Pass; Windows + disabled → Warn |
| `hf_reachable` | semantic | optional | TCP connect to `huggingface.co:443`; **only emitted with `--network`** |

\* Optional in the sense that they do not affect the exit code. The `embeddings`
  feature makes `semantic_ready: false` when it is missing, and so does a failed
  `model_cache_present`.

### Readiness gates

- **`structural_ready`**: all `required` structural checks pass. This is the
  minimum needed for `eg scan`, `eg init` and `eg ingest` to work. Another process can
  still have the store open when a command writes to it: that is
  [`store_contended`](embedded-concurrency.md), and no fault of the setup.
- **`semantic_ready`**: `structural_ready` AND the `embeddings` feature is
  compiled in AND the model is there or can be downloaded.
- **`overall_ready`**: equals `structural_ready`. Semantic is an enhancement,
  not required for overall readiness.

---

## Exit codes

| Code | Meaning |
|---|---|
| `0` | All required checks pass (`structural_ready: true`) |
| `1` | At least one required check failed (`structural_ready: false`) |

Warn, Skipped, and optional failures never affect the exit code.

---

## JSON output (stable contract)

```json
{
  "schema_version": 2,
  "repository_path": "/path/to/repo",
  "overall_ready": true,
  "structural_ready": true,
  "semantic_ready": true,
  "next_command": "eg init /path/to/repo --data-dir .egregore",
  "checks": [
    {
      "id": "repository_path",
      "status": "pass",
      "requirement": "required",
      "gate": "structural",
      "summary": "repository path exists: /path/to/repo",
      "path": "/path/to/repo"
    },
    {
      "id": "git_available",
      "status": "pass",
      "requirement": "required",
      "gate": "structural",
      "summary": "git binary is available on PATH"
    },
    ...
    {
      "id": "model_cache_present",
      "status": "warn",
      "requirement": "optional",
      "gate": "semantic",
      "summary": "the first search by meaning downloads the model (18 MB)",
      "path": "/home/user/.cache/huggingface/hub/models--minishlab--blink-code-16M-int8"
    }
  ]
}
```

Stable fields: `schema_version`, `repository_path`, `overall_ready`,
`structural_ready`, `semantic_ready`, `next_command`, and in each check: `id`,
`status`, `requirement`, `gate`, `summary`. Optional fields (`remediation`, `path`)
are omitted when not applicable.

Check order is always sorted by the canonical `CheckId` discriminant order
(the order shown in the check matrix table above). The JSON schema version is
bumped if the field layout changes.

---

## Text output (human-readable, not a stable parsing contract)

```
eg doctor — setup preflight (schema v2)
repository: /path/to/repo

[ok]   repository path exists: /path/to/repo
[ok]   git binary is available on PATH
[ok]   git history is readable
[ok]   output path parent is writable: graph.jsonl
[ok]   data directory is writable: .egregore
[ok]   Hugging Face cache: /home/user/.cache/huggingface/hub
[ok]   model of a search by meaning: minishlab/blink-code-16M-int8
[ok]   built with the embeddings feature (eg query semantic is available)
[warn] the first search by meaning downloads the model (18 MB)
[ok]   Hugging Face cache directory is readable
[--]   skipped — not running on Windows

overall: ready  structural: ready  semantic: ready
next: eg init /path/to/repo --data-dir .egregore
```

---

## Read-only guarantee

`eg doctor` never downloads models, creates graph records, mutates `.egregore`,
or contacts hosted services
unless `--network` is explicitly passed.

The one pragmatic exception: writability probing creates a uniquely-named
temporary file (`.egregore-doctor-probe-<pid>`) in the target directory and
immediately removes it. This probe is self-cleaning and invisible to concurrent
processes.

---

## Secret safety

The preflight report never prints bearer tokens, Hugging Face tokens, environment
variable values that look secret-bearing, raw transcript text, command output
payloads, patch hunks, issue bodies, or graph record payloads.

Allowed in the report: safe filesystem paths, stable check IDs, boolean-derived
status strings, the name of the model, and static remediation templates.

This guarantee is structural: the `Observations` type that carries environment
probe results has no field capable of holding a raw env value — every
secret-adjacent input is reduced to a `bool` or a safe resolved `PathBuf`
before the report is built.

---

## Hugging Face cache resolution

The HF cache directory is resolved using the standard Hugging Face convention:

1. `HF_HUB_CACHE` if set and non-empty
2. `$HF_HOME/hub` if `HF_HOME` is set and non-empty
3. `$XDG_CACHE_HOME/huggingface/hub` if `XDG_CACHE_HOME` is set and non-empty (non-Windows)
4. `<home>/.cache/huggingface/hub` (default)

This mirrors `huggingface_hub`, which bases its default cache on `XDG_CACHE_HOME`
when that variable is set. The resolved path (never the env value) appears in the
report as the `hf_cache_location` check's `path` field.

The `model_cache_present` check requires a non-empty `snapshots/` subdirectory
under the model slug directory — a bare top-level `models--…` directory left
behind by an interrupted download does not count as present.
