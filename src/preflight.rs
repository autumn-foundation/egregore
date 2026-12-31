//! Local setup preflight report for the `eg doctor` command (issue #75).
//!
//! Classifies machine readiness for a store and for a search by meaning, before
//! agents rely on it.
//!
//! # Design
//!
//! The module uses a pure/impure split so the entire fixture matrix is
//! testable without real git or network access:
//!
//! - [`build_report`]: pure, deterministic, no I/O.
//! - [`gather_observations`]: the only impure code; reduces every env-sensitive
//!   input to plain booleans and safe resolved paths.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::code_search::MODEL_NAME;

/// Schema version stamped on every doctor report.
/// Bump on breaking JSON field changes.
pub const DOCTOR_SCHEMA_VERSION: u32 = 2;

/// The directory of [`MODEL_NAME`] in the Hugging Face cache.
fn model_dir(hf_cache_dir: &Path) -> PathBuf {
    hf_cache_dir.join(format!("models--{}", MODEL_NAME.replace('/', "--")))
}

// ── Stable machine-readable identifiers ────────────────────────────────────

/// Stable check identifiers.
///
/// The serialised `snake_case` string is the machine contract — never rename a
/// variant's serialised form without bumping [`DOCTOR_SCHEMA_VERSION`].
/// Declaration order **is** the canonical output order (the `Ord` derive uses
/// discriminant order).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckId {
    // ── Structural ──────────────────────────────────────────────────────────
    /// The repository path exists and is accessible.
    RepositoryPath,
    /// `git` binary is available on PATH.
    GitAvailable,
    /// The repository has readable Git history (optional by default; promoted
    /// to required by `--require-history`).
    GitHistoryReadable,
    /// Parent directory of `--out` is writable.
    OutputPathWritable,
    /// `--data-dir` is writable (or its parent, if it does not yet exist).
    DataDirWritable,
    /// The embedded `AletheiaDB` store could be opened at `--data-dir` (it
    /// holds a store of this version, or nothing). Skipped when the `embedded-aletheiadb` adapter is not compiled in.
    EmbeddedStoreOpenable,
    // ── Informational (always Pass) ─────────────────────────────────────────
    /// Resolved Hugging Face cache path (always Pass; informational).
    HfCacheLocation,
    /// The model of a search by meaning (always Pass; informational).
    EmbeddingModelIdentity,
    // ── Semantic ─────────────────────────────────────────────────────────────
    /// This binary was compiled with the `embeddings` feature (Warn when not,
    /// since that build has no search by meaning).
    EmbeddingsFeatureEnabled,
    /// Expected model directory is present under the HF cache.
    ModelCachePresent,
    /// HF cache path is readable.
    HfCacheReadable,
    /// Windows Developer Mode or registry symlinks are enabled (Warn on
    /// Windows when disabled; Skipped on non-Windows).
    WindowsSymlinkSupport,
    /// Hugging Face host is TCP-reachable (only included with `--network`).
    HfReachable,
}

/// Per-check pass/fail/warn/skipped status.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// The check criterion is satisfied.
    Pass,
    /// The check criterion is not satisfied.
    Fail,
    /// The check found a non-fatal issue worth surfacing.
    Warn,
    /// The check does not apply in this environment and was not run.
    Skipped,
}

/// Whether a check is required for the exit code.
///
/// A [`Requirement::Optional`] check never affects the exit code regardless
/// of its status.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Requirement {
    /// A [`CheckStatus::Fail`] on this check causes exit 1.
    Required,
    /// Failure and warnings on this check never affect the exit code.
    Optional,
}

/// Which readiness gate a check feeds.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    /// Feeds `structural_ready`.
    Structural,
    /// Feeds `semantic_ready` (also requires `structural_ready`).
    Semantic,
    /// Informational only; never feeds any readiness gate.
    None,
}

/// One diagnosed check in the preflight report.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Check {
    /// Stable machine-readable check identifier.
    pub id: CheckId,
    /// Outcome of the check.
    pub status: CheckStatus,
    /// Whether this check contributes to the exit code.
    pub requirement: Requirement,
    /// Which readiness gate this check feeds.
    pub gate: Gate,
    /// One-line human summary containing only safe paths and static templates.
    pub summary: String,
    /// Shortest actionable remediation hint. `None` when status is Pass or Skipped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
    /// Safe resolved path this check concerns (HF cache dir, out path, etc.)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

/// Preflight report returned by [`build_report`] and serialised by `eg doctor`.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct PreflightReport {
    /// Schema version — bump on breaking JSON changes.
    pub schema_version: u32,
    /// Canonicalised repository path that was inspected.
    pub repository_path: PathBuf,
    /// `true` when the structural scan/ingest workflow can proceed.
    /// Equals [`structural_ready`](Self::structural_ready).
    pub overall_ready: bool,
    /// `true` when all required structural checks pass.
    pub structural_ready: bool,
    /// `true` when structural *and* all required-for-semantic checks pass.
    pub semantic_ready: bool,
    /// Shortest next command for the local workflow given the current state.
    pub next_command: String,
    /// Ordered checks; always sorted by [`CheckId`] discriminant.
    pub checks: Vec<Check>,
}

// ── Config + Observations ────────────────────────────────────────────────────

/// CLI-derived configuration for a `doctor` run.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct DoctorConfig {
    /// Repository path to inspect (from positional arg, default `.`).
    pub repo_path: PathBuf,
    /// Output JSONL path whose writability is checked (default `graph.jsonl`).
    pub out: PathBuf,
    /// Embedded data directory whose writability is checked (default `.egregore`).
    pub data_dir: PathBuf,
    /// Promote git-history readability from optional to required.
    pub require_history: bool,
    /// Perform an optional Hugging Face TCP reachability check.
    pub network: bool,
}

/// Pure snapshot of environment observations used to build a [`PreflightReport`].
///
/// Contains no raw environment variable values — only booleans, resolved safe
/// paths, and public compile-time constants. Construct this directly in tests
/// and pass to [`build_report`] without touching the filesystem.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Observations {
    // ── structural ───────────────────────────────────────────────────────────
    /// Canonicalised repository path (or the input if canonicalisation fails).
    pub repo_path: PathBuf,
    /// Repository path is an existing, **readable** directory. `scan` rejects
    /// non-directories in `validate_repository` and then calls `read_dir` on the
    /// root in `discover_source_files`, so an unreadable directory fails too.
    pub repo_path_is_dir: bool,
    /// `git --version` returned exit 0.
    pub git_available: bool,
    /// `git -C <repo> rev-parse --git-dir` returned exit 0.
    pub is_git_repo: bool,
    /// `git -C <repo> log -1` returned exit 0.
    pub git_history_readable: bool,
    /// Resolved output JSONL path.
    pub out_path: PathBuf,
    /// Parent directory of `out_path` is writable (probe: create+remove temp).
    pub out_writable: bool,
    /// Resolved data directory path.
    pub data_dir: PathBuf,
    /// Data directory (or its nearest existing ancestor) is writable.
    pub data_dir_writable: bool,
    /// Whether this binary includes the embedded `AletheiaDB` adapter
    /// (`embedded-aletheiadb` feature). When false, the embedded-store-open
    /// check is not applicable and is reported as Skipped.
    pub embedded_adapter_available: bool,
    /// Why a command cannot open or make a store in `--data-dir`: it holds the
    /// store of an older eg, or something that is not a store. `None` when
    /// one can (or the adapter is unavailable).
    pub embedded_open_block: Option<String>,

    // ── semantic / HF ────────────────────────────────────────────────────────
    /// Resolved HF cache directory (safe path — no token values).
    pub hf_cache_dir: PathBuf,
    /// HF cache directory is readable.
    pub hf_cache_readable: bool,
    /// `HF_HUB_OFFLINE` (or `TRANSFORMERS_OFFLINE`) is set to a truthy value.
    pub hf_offline: bool,
    /// Expected model subdirectory found under `hf_cache_dir`.
    pub model_cache_present: bool,
    /// This binary was compiled with the `embeddings` feature, so
    /// `eg query semantic` exists. Gathered via `cfg!`.
    pub embeddings_feature_enabled: bool,

    // ── platform ─────────────────────────────────────────────────────────────
    /// Running on Windows.
    pub is_windows: bool,
    /// Windows Developer Mode / symlinks enabled. `None` on non-Windows.
    pub windows_symlinks_enabled: Option<bool>,

    // ── network (only gathered when config.network == true) ──────────────────
    /// TCP connection to `huggingface.co:443` succeeded. `None` when not probed.
    pub hf_reachable: Option<bool>,

    // ── flags echoed from config for classification ───────────────────────────
    /// `--require-history` was passed.
    pub require_history: bool,
    /// `--network` was passed.
    pub network_checked: bool,
}

// ── Check builders ───────────────────────────────────────────────────────────

fn check_repository_path(obs: &Observations) -> Check {
    if obs.repo_path_is_dir {
        Check {
            id: CheckId::RepositoryPath,
            status: CheckStatus::Pass,
            requirement: Requirement::Required,
            gate: Gate::Structural,
            summary: format!(
                "repository path is a readable directory: {}",
                obs.repo_path.display()
            ),
            remediation: None,
            path: Some(obs.repo_path.clone()),
        }
    } else {
        Check {
            id: CheckId::RepositoryPath,
            status: CheckStatus::Fail,
            requirement: Requirement::Required,
            gate: Gate::Structural,
            summary: format!(
                "repository path is not a readable directory: {}",
                obs.repo_path.display()
            ),
            remediation: Some(
                "pass a readable directory to scan: eg doctor <DIR> \
                 (scan rejects file paths and unreadable roots)"
                    .to_owned(),
            ),
            path: Some(obs.repo_path.clone()),
        }
    }
}

fn check_git_available(obs: &Observations) -> Check {
    if obs.git_available {
        Check {
            id: CheckId::GitAvailable,
            status: CheckStatus::Pass,
            requirement: Requirement::Required,
            gate: Gate::Structural,
            summary: "git binary is available on PATH".to_owned(),
            remediation: None,
            path: None,
        }
    } else {
        Check {
            id: CheckId::GitAvailable,
            status: CheckStatus::Fail,
            requirement: Requirement::Required,
            gate: Gate::Structural,
            summary: "git binary not found on PATH".to_owned(),
            remediation: Some(
                "install git (https://git-scm.com/downloads), then re-run: eg doctor".to_owned(),
            ),
            path: None,
        }
    }
}

fn check_git_history_readable(obs: &Observations) -> Check {
    let requirement = if obs.require_history {
        Requirement::Required
    } else {
        Requirement::Optional
    };
    let ok = obs.is_git_repo && obs.git_history_readable;

    if ok {
        Check {
            id: CheckId::GitHistoryReadable,
            status: CheckStatus::Pass,
            requirement,
            gate: Gate::Structural,
            summary: "git history is readable".to_owned(),
            remediation: None,
            path: None,
        }
    } else if !obs.is_git_repo {
        let remediation = if obs.require_history {
            "run inside a git repository, or drop --require-history".to_owned()
        } else {
            "run inside a git repository to enable scan-history".to_owned()
        };
        Check {
            id: CheckId::GitHistoryReadable,
            status: CheckStatus::Fail,
            requirement,
            gate: Gate::Structural,
            summary: format!(
                "directory is not a git repository: {}",
                obs.repo_path.display()
            ),
            remediation: Some(remediation),
            path: Some(obs.repo_path.clone()),
        }
    } else {
        Check {
            id: CheckId::GitHistoryReadable,
            status: CheckStatus::Fail,
            requirement,
            gate: Gate::Structural,
            summary: "git history is not readable".to_owned(),
            remediation: Some(
                "check that the repository has at least one commit: git log -1".to_owned(),
            ),
            path: None,
        }
    }
}

fn check_output_path_writable(obs: &Observations) -> Check {
    if obs.out_writable {
        Check {
            id: CheckId::OutputPathWritable,
            status: CheckStatus::Pass,
            requirement: Requirement::Required,
            gate: Gate::Structural,
            summary: format!("output path parent is writable: {}", obs.out_path.display()),
            remediation: None,
            path: Some(obs.out_path.clone()),
        }
    } else {
        Check {
            id: CheckId::OutputPathWritable,
            status: CheckStatus::Fail,
            requirement: Requirement::Required,
            gate: Gate::Structural,
            summary: format!(
                "output path parent is not writable: {}",
                obs.out_path.display()
            ),
            remediation: Some("choose a writable --out path: eg doctor --out <path>".to_owned()),
            path: Some(obs.out_path.clone()),
        }
    }
}

fn check_data_dir_writable(obs: &Observations) -> Check {
    if !obs.embedded_adapter_available {
        // Without the embedded adapter the only structural ingest path is
        // `ingest --adapter dry-run`, which never uses `--data-dir`.
        return Check {
            id: CheckId::DataDirWritable,
            status: CheckStatus::Skipped,
            requirement: Requirement::Optional,
            gate: Gate::Structural,
            summary: "skipped — embedded AletheiaDB adapter not compiled in this build".to_owned(),
            remediation: None,
            path: None,
        };
    }
    if obs.data_dir_writable {
        Check {
            id: CheckId::DataDirWritable,
            status: CheckStatus::Pass,
            requirement: Requirement::Required,
            gate: Gate::Structural,
            summary: format!("data directory is writable: {}", obs.data_dir.display()),
            remediation: None,
            path: Some(obs.data_dir.clone()),
        }
    } else {
        Check {
            id: CheckId::DataDirWritable,
            status: CheckStatus::Fail,
            requirement: Requirement::Required,
            gate: Gate::Structural,
            summary: format!("data directory is not writable: {}", obs.data_dir.display()),
            remediation: Some(
                "choose a writable --data-dir: eg doctor --data-dir <path>".to_owned(),
            ),
            path: Some(obs.data_dir.clone()),
        }
    }
}

fn check_embedded_store_openable(obs: &Observations) -> Check {
    if !obs.embedded_adapter_available {
        return Check {
            id: CheckId::EmbeddedStoreOpenable,
            status: CheckStatus::Skipped,
            requirement: Requirement::Optional,
            gate: Gate::Structural,
            summary: "skipped — embedded AletheiaDB adapter not compiled in this build".to_owned(),
            remediation: None,
            path: None,
        };
    }
    let (status, can) = match obs.embedded_open_block {
        None => (CheckStatus::Pass, "can"),
        Some(_) => (CheckStatus::Fail, "cannot"),
    };
    Check {
        id: CheckId::EmbeddedStoreOpenable,
        status,
        requirement: Requirement::Required,
        gate: Gate::Structural,
        summary: format!(
            "embedded store {can} be opened at: {}",
            obs.data_dir.display()
        ),
        remediation: obs.embedded_open_block.clone(),
        path: Some(obs.data_dir.clone()),
    }
}

fn check_hf_cache_location(obs: &Observations) -> Check {
    Check {
        id: CheckId::HfCacheLocation,
        status: CheckStatus::Pass,
        requirement: Requirement::Optional,
        gate: Gate::None,
        summary: format!("Hugging Face cache: {}", obs.hf_cache_dir.display()),
        remediation: None,
        path: Some(obs.hf_cache_dir.clone()),
    }
}

fn check_embedding_model_identity() -> Check {
    Check {
        id: CheckId::EmbeddingModelIdentity,
        status: CheckStatus::Pass,
        requirement: Requirement::Optional,
        gate: Gate::None,
        summary: format!("model of a search by meaning: {MODEL_NAME}"),
        remediation: None,
        path: None,
    }
}

fn check_embeddings_feature(obs: &Observations) -> Check {
    if obs.embeddings_feature_enabled {
        Check {
            id: CheckId::EmbeddingsFeatureEnabled,
            status: CheckStatus::Pass,
            requirement: Requirement::Optional,
            gate: Gate::Semantic,
            summary: "embeddings feature is compiled in (eg query semantic is available)"
                .to_owned(),
            remediation: None,
            path: None,
        }
    } else {
        Check {
            id: CheckId::EmbeddingsFeatureEnabled,
            status: CheckStatus::Warn,
            requirement: Requirement::Optional,
            gate: Gate::Semantic,
            summary: "this binary was built without the embeddings feature; \
                      eg query semantic is unavailable"
                .to_owned(),
            remediation: Some(
                "rebuild with default features (or --features embeddings) to enable semantic search"
                    .to_owned(),
            ),
            path: None,
        }
    }
}

fn check_model_cache_present(obs: &Observations) -> Check {
    let model = model_dir(&obs.hf_cache_dir);
    let (status, summary, remediation) = if obs.model_cache_present {
        let summary = format!("model cache found: {}", model.display());
        (CheckStatus::Pass, summary, None)
    } else if obs.hf_offline {
        (
            CheckStatus::Fail,
            format!(
                "offline mode is on, and the model is not under {}",
                obs.hf_cache_dir.display()
            ),
            Some(UNSET_OFFLINE.to_owned()),
        )
    } else {
        (
            CheckStatus::Warn,
            "the first search by meaning downloads the model (18 MB)".to_owned(),
            None,
        )
    };
    Check {
        id: CheckId::ModelCachePresent,
        status,
        requirement: Requirement::Optional,
        gate: Gate::Semantic,
        summary,
        remediation,
        path: Some(model),
    }
}

/// What lets the first search by meaning download the model.
const UNSET_OFFLINE: &str = "unset HF_HUB_OFFLINE and TRANSFORMERS_OFFLINE: \
     the first search by meaning downloads the model (18 MB)";

fn check_hf_cache_readable(obs: &Observations) -> Check {
    if obs.hf_cache_readable {
        Check {
            id: CheckId::HfCacheReadable,
            status: CheckStatus::Pass,
            requirement: Requirement::Optional,
            gate: Gate::Semantic,
            summary: "Hugging Face cache directory is readable".to_owned(),
            remediation: None,
            path: Some(obs.hf_cache_dir.clone()),
        }
    } else {
        Check {
            id: CheckId::HfCacheReadable,
            status: CheckStatus::Warn,
            requirement: Requirement::Optional,
            gate: Gate::Semantic,
            summary: format!(
                "Hugging Face cache directory is not readable: {}",
                obs.hf_cache_dir.display()
            ),
            remediation: Some(
                "check permissions on the HF cache directory or set HF_HUB_CACHE to a readable path"
                    .to_owned(),
            ),
            path: Some(obs.hf_cache_dir.clone()),
        }
    }
}

fn check_windows_symlink_support(obs: &Observations) -> Check {
    if obs.is_windows {
        match obs.windows_symlinks_enabled {
            Some(true) => Check {
                id: CheckId::WindowsSymlinkSupport,
                status: CheckStatus::Pass,
                requirement: Requirement::Optional,
                gate: Gate::Semantic,
                summary: "Windows symlink support is enabled (Developer Mode)".to_owned(),
                remediation: None,
                path: None,
            },
            _ => Check {
                id: CheckId::WindowsSymlinkSupport,
                status: CheckStatus::Warn,
                requirement: Requirement::Optional,
                gate: Gate::Semantic,
                summary: "Windows symlink support may not be enabled; \
                          Hugging Face hub uses symlinks for cache deduplication"
                    .to_owned(),
                remediation: Some(
                    "enable Developer Mode in Windows Settings → For Developers, \
                     or set HF_HUB_DISABLE_SYMLINKS_WARNING=1 to suppress the warning"
                        .to_owned(),
                ),
                path: None,
            },
        }
    } else {
        Check {
            id: CheckId::WindowsSymlinkSupport,
            status: CheckStatus::Skipped,
            requirement: Requirement::Optional,
            gate: Gate::Semantic,
            summary: "skipped — not running on Windows".to_owned(),
            remediation: None,
            path: None,
        }
    }
}

fn check_hf_reachable(obs: &Observations) -> Check {
    match obs.hf_reachable {
        Some(true) => Check {
            id: CheckId::HfReachable,
            status: CheckStatus::Pass,
            requirement: Requirement::Optional,
            gate: Gate::Semantic,
            summary: "huggingface.co:443 is TCP-reachable".to_owned(),
            remediation: None,
            path: None,
        },
        Some(false) => Check {
            id: CheckId::HfReachable,
            status: CheckStatus::Warn,
            requirement: Requirement::Optional,
            gate: Gate::Semantic,
            summary: "huggingface.co:443 is not reachable from this machine".to_owned(),
            remediation: Some(
                "check network connectivity or use an already-primed local cache".to_owned(),
            ),
            path: None,
        },
        None => Check {
            id: CheckId::HfReachable,
            status: CheckStatus::Skipped,
            requirement: Requirement::Optional,
            gate: Gate::Semantic,
            summary: "skipped — network check not performed".to_owned(),
            remediation: None,
            path: None,
        },
    }
}

// ── Pure report builder ──────────────────────────────────────────────────────

/// Build a [`PreflightReport`] from a pure `Observations` snapshot.
///
/// This function is deterministic and performs no I/O. The full fixture matrix
/// in the unit tests targets this function directly.
#[must_use]
pub fn build_report(config: &DoctorConfig, obs: &Observations) -> PreflightReport {
    let mut checks = vec![
        check_repository_path(obs),
        check_git_available(obs),
        check_git_history_readable(obs),
        check_output_path_writable(obs),
        check_data_dir_writable(obs),
        check_embedded_store_openable(obs),
        check_hf_cache_location(obs),
        check_embedding_model_identity(),
        check_embeddings_feature(obs),
        check_model_cache_present(obs),
        check_hf_cache_readable(obs),
        check_windows_symlink_support(obs),
    ];

    if obs.network_checked {
        checks.push(check_hf_reachable(obs));
    }

    // Sort by CheckId discriminant for canonical output order.
    checks.sort_by_key(|c| c.id);

    // Structural: all Required Structural checks must Pass.
    let structural_ready = checks.iter().all(|c| {
        !(c.gate == Gate::Structural
            && c.requirement == Requirement::Required
            && c.status == CheckStatus::Fail)
    });

    // A search by meaning needs a store, the `embeddings` feature, and the model:
    // in the cache, or by a download.
    let model_cache_ready = !checks
        .iter()
        .any(|c| c.id == CheckId::ModelCachePresent && c.status == CheckStatus::Fail);
    let semantic_ready = structural_ready && obs.embeddings_feature_enabled && model_cache_ready;

    let overall_ready = structural_ready;

    let next_command = compute_next_command(config, obs, &checks, structural_ready, semantic_ready);

    PreflightReport {
        schema_version: DOCTOR_SCHEMA_VERSION,
        repository_path: obs.repo_path.clone(),
        overall_ready,
        structural_ready,
        semantic_ready,
        next_command,
        checks,
    }
}

/// Compute the shortest next command for the local workflow (pure).
fn compute_next_command(
    config: &DoctorConfig,
    obs: &Observations,
    checks: &[Check],
    structural_ready: bool,
    semantic_ready: bool,
) -> String {
    if !structural_ready {
        // Return the remediation of the first failing Required check.
        if let Some(rem) = checks
            .iter()
            .find(|c| c.requirement == Requirement::Required && c.status == CheckStatus::Fail)
            .and_then(|c| c.remediation.as_deref())
        {
            return rem.to_owned();
        }
        return "re-run: eg doctor to diagnose setup issues".to_owned();
    }

    if !semantic_ready {
        if !obs.embeddings_feature_enabled {
            return "rebuild with default features (or --features embeddings) \
                    to enable semantic search"
                .to_owned();
        }
        return UNSET_OFFLINE.to_owned();
    }

    format!(
        "eg init {} --data-dir {}",
        config.repo_path.display(),
        config.data_dir.display()
    )
}

// ── Human-readable renderer ──────────────────────────────────────────────────

/// Render a [`PreflightReport`] as human-readable text for `--format text`.
///
/// Pure function — the JSON format remains the stable machine-readable contract.
#[must_use]
pub fn render_doctor_text(report: &PreflightReport) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "eg doctor — setup preflight (schema v{})\nrepository: {}\n",
        report.schema_version,
        report.repository_path.display()
    );

    for check in &report.checks {
        let glyph = match check.status {
            CheckStatus::Pass => "[ok]  ",
            CheckStatus::Fail => "[fail]",
            CheckStatus::Warn => "[warn]",
            CheckStatus::Skipped => "[--]  ",
        };
        let _ = writeln!(out, "{glyph} {}", check.summary);
        if let Some(rem) = &check.remediation {
            let _ = writeln!(out, "        → {rem}");
        }
    }

    let verdict = if report.overall_ready {
        "ready"
    } else {
        "not ready"
    };
    let structural = if report.structural_ready {
        "ready"
    } else {
        "not ready"
    };
    let semantic = if report.semantic_ready {
        "ready"
    } else {
        "not ready"
    };
    let _ = writeln!(
        out,
        "\noverall: {verdict}  structural: {structural}  semantic: {semantic}\nnext: {}",
        report.next_command
    );
    out
}

// ── Impure observations gatherer ─────────────────────────────────────────────

/// Probe the real environment and return a safe [`Observations`] snapshot.
///
/// The only impure code in this module. All probe failures become `false`/`None`
/// so `eg doctor` never crashes on the broken environment it is diagnosing.
/// No env value (HF token, API key, etc.) is stored — only resolved paths and
/// boolean outcomes.
#[must_use]
pub fn gather_observations(config: &DoctorConfig) -> Observations {
    let repo_path = config
        .repo_path
        .canonicalize()
        .unwrap_or_else(|_| config.repo_path.clone());
    // `scan` recursively reads the tree via `discover_source_files`, so the
    // repo check must reflect full traversability — not just the readable root.
    // Reuse the exact discovery `scan` uses: an unreadable root or descendant
    // directory makes it (and therefore `scan`) fail.
    let repo_path_is_dir =
        config.repo_path.is_dir() && crate::fs::discover_source_files(&config.repo_path).is_ok();

    let git_available = crate::git_command::git()
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());

    let is_git_repo = git_available
        && crate::git_command::git()
            .args(["-C", &repo_path.to_string_lossy(), "rev-parse", "--git-dir"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());

    let git_history_readable = is_git_repo
        && crate::git_command::git()
            .args(["-C", &repo_path.to_string_lossy(), "log", "-1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());

    let out_path = config.out.clone();
    let out_writable = probe_out_writable(&out_path);

    let data_dir = config.data_dir.clone();
    let data_dir_writable = probe_data_dir_writable(&data_dir);

    let embedded_adapter_available = cfg!(feature = "embedded-aletheiadb");
    let embedded_open_block = compute_embedded_open_block(&data_dir);

    let hf_cache_dir = resolve_hf_cache_dir();
    let hf_cache_readable = hf_cache_dir.exists() && std::fs::read_dir(&hf_cache_dir).is_ok();
    let hf_offline = is_hf_offline();
    let model_cache_present = model_snapshot_present(&hf_cache_dir);

    let embeddings_feature_enabled = cfg!(feature = "embeddings");

    let is_windows = cfg!(windows);
    let windows_symlinks_enabled = is_windows.then(probe_windows_symlinks);

    let hf_reachable = config.network.then(|| tcp_reachable("huggingface.co:443"));

    Observations {
        repo_path,
        repo_path_is_dir,
        git_available,
        is_git_repo,
        git_history_readable,
        out_path,
        out_writable,
        data_dir,
        data_dir_writable,
        embedded_adapter_available,
        embedded_open_block,
        hf_cache_dir,
        hf_cache_readable,
        hf_offline,
        model_cache_present,
        embeddings_feature_enabled,
        is_windows,
        windows_symlinks_enabled,
        hf_reachable,
        require_history: config.require_history,
        network_checked: config.network,
    }
}

fn nearest_existing_ancestor(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    loop {
        if current.exists() {
            return current;
        }
        match current.parent() {
            Some(p) if !p.as_os_str().is_empty() => current = p.to_path_buf(),
            _ => return PathBuf::from("."),
        }
    }
}

/// Probe writability by exclusively creating, then dropping, a temp file.
///
/// This is the one pragmatic relaxation of "read-only": the probe is transient
/// and self-cleaning. `tempfile` creates a uniquely-named file with `O_EXCL`
/// semantics and removes it on drop, so an existing file or symlink at any
/// predictable path is never truncated or deleted.
fn probe_writable(dir: &Path) -> bool {
    tempfile::Builder::new()
        .prefix(".egregore-doctor-probe-")
        .tempfile_in(dir)
        .is_ok()
}

/// Probe whether `scan`/`ingest` could write the output JSONL at `out_path`.
///
/// When `out_path` already exists, `scan` writes to that exact path, so probing
/// only the parent is insufficient: an existing directory is never a valid file
/// target, and an existing read-only file would fail at write time. Otherwise
/// fall back to probing the parent directory.
fn probe_out_writable(out_path: &Path) -> bool {
    if out_path.is_dir() {
        // `scan` would try to write a file at a directory path → always fails.
        return false;
    }
    if out_path.exists() {
        // Existing file: writable iff it can be opened for writing (no truncate,
        // so the probe does not alter the file's contents).
        return std::fs::OpenOptions::new()
            .write(true)
            .open(out_path)
            .is_ok();
    }
    // Does not exist yet: the parent directory must accept a new file.
    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    probe_writable(&parent)
}

/// Whether a command can write a store to `data_dir`, or make it in the nearest directory that
/// is there.
fn probe_data_dir_writable(data_dir: &Path) -> bool {
    probe_writable(&nearest_existing_ancestor(data_dir))
}

/// Why a command cannot open or make a store in `data_dir`. Writes nothing.
#[cfg(feature = "embedded-aletheiadb")]
fn compute_embedded_open_block(data_dir: &Path) -> Option<String> {
    crate::cli::store_refusal(data_dir)
}

/// Embedded adapter is not compiled in, so there is nothing to gate on.
#[cfg(not(feature = "embedded-aletheiadb"))]
#[allow(clippy::missing_const_for_fn)]
fn compute_embedded_open_block(_data_dir: &Path) -> Option<String> {
    None
}

/// Whether a usable model snapshot exists under the HF cache.
///
/// A bare top-level `models--…` directory can be left behind by an interrupted
/// download, so require a non-empty `snapshots/` subdirectory rather than
/// accepting any directory with the expected slug.
fn model_snapshot_present(hf_cache_dir: &Path) -> bool {
    let snapshots = model_dir(hf_cache_dir).join("snapshots");
    std::fs::read_dir(&snapshots).is_ok_and(|mut entries| entries.next().is_some())
}

/// Resolve the HF cache directory per HF convention (safe path, never a token).
///
/// Resolution order: `HF_HUB_CACHE` → `$HF_HOME/hub` →
/// `$XDG_CACHE_HOME/huggingface/hub` (non-Windows) →
/// `<home>/.cache/huggingface/hub`. This mirrors `huggingface_hub`, which bases
/// its default cache on `XDG_CACHE_HOME` when set.
fn resolve_hf_cache_dir() -> PathBuf {
    if let Some(v) = std::env::var_os("HF_HUB_CACHE").filter(|v| !v.is_empty()) {
        return PathBuf::from(v);
    }
    if let Some(v) = std::env::var_os("HF_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(v).join("hub");
    }
    #[cfg(not(windows))]
    if let Some(v) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(v).join("huggingface").join("hub");
    }
    home_dir().map_or_else(
        || PathBuf::from(".cache/huggingface/hub"),
        |h| h.join(".cache").join("huggingface").join("hub"),
    )
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let drive = std::env::var_os("HOMEDRIVE")?;
                let path = std::env::var_os("HOMEPATH")?;
                let mut p = PathBuf::from(drive);
                p.push(path);
                Some(p)
            })
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

fn is_hf_offline() -> bool {
    for var in &["HF_HUB_OFFLINE", "TRANSFORMERS_OFFLINE"] {
        if let Ok(v) = std::env::var(var) {
            let v = v.trim();
            if v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes") {
                return true;
            }
        }
    }
    false
}

fn tcp_reachable(addr: &str) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;
    // Resolve the hostname (e.g. `huggingface.co:443`) to one or more socket
    // addresses, then try connecting to each. A bare `SocketAddr` parse would
    // reject hostnames and always report unreachable.
    let Ok(addrs) = addr.to_socket_addrs() else {
        return false;
    };
    for socket_addr in addrs {
        if TcpStream::connect_timeout(&socket_addr, Duration::from_secs(5)).is_ok() {
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn probe_windows_symlinks() -> bool {
    // Probe inside a freshly created, uniquely named temp directory so no
    // predictable path is ever truncated or removed. The directory (and its
    // contents) is deleted when the `TempDir` is dropped.
    let Ok(dir) = tempfile::tempdir() else {
        return false;
    };
    let target = dir.path().join("target");
    if std::fs::write(&target, b"").is_err() {
        return false;
    }
    let link = dir.path().join("link");
    std::os::windows::fs::symlink_file(&target, &link).is_ok()
}

#[cfg(not(windows))]
const fn probe_windows_symlinks() -> bool {
    false
}

// ── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_obs_structural() -> Observations {
        Observations {
            repo_path: PathBuf::from("/repo"),
            repo_path_is_dir: true,
            git_available: true,
            is_git_repo: true,
            git_history_readable: true,
            out_path: PathBuf::from("/repo/graph.jsonl"),
            out_writable: true,
            data_dir: PathBuf::from("/repo/.egregore"),
            data_dir_writable: true,
            embedded_adapter_available: true,
            embedded_open_block: None,
            hf_cache_dir: PathBuf::from("/home/user/.cache/huggingface/hub"),
            hf_cache_readable: true,
            hf_offline: false,
            model_cache_present: false,
            embeddings_feature_enabled: true,
            is_windows: false,
            windows_symlinks_enabled: None,
            hf_reachable: None,
            require_history: false,
            network_checked: false,
        }
    }

    fn ready_obs_semantic() -> Observations {
        Observations {
            model_cache_present: true,
            ..ready_obs_structural()
        }
    }

    fn default_config() -> DoctorConfig {
        DoctorConfig {
            repo_path: PathBuf::from("/repo"),
            out: PathBuf::from("/repo/graph.jsonl"),
            data_dir: PathBuf::from("/repo/.egregore"),
            require_history: false,
            network: false,
        }
    }

    fn find_check(report: &PreflightReport, id: CheckId) -> Option<&Check> {
        report.checks.iter().find(|c| c.id == id)
    }

    // ── Fixtures: ready states ────────────────────────────────────────────────

    #[test]
    fn a_missing_model_is_downloaded_later() {
        let report = build_report(&default_config(), &ready_obs_structural());
        assert!(report.structural_ready, "structural should be ready");
        assert!(report.semantic_ready, "the first search gets the model");
        let c = find_check(&report, CheckId::ModelCachePresent).unwrap();
        assert_eq!(c.status, CheckStatus::Warn);
        assert!(report.overall_ready, "overall_ready == structural_ready");
    }

    #[test]
    fn ready_semantic_all_three_ready() {
        let report = build_report(&default_config(), &ready_obs_semantic());
        assert!(report.structural_ready);
        assert!(report.semantic_ready);
        assert!(report.overall_ready);
    }

    #[test]
    fn overall_ready_equals_structural_ready() {
        let r_a = build_report(&default_config(), &ready_obs_structural());
        let r_b = build_report(&default_config(), &ready_obs_semantic());
        assert_eq!(r_a.overall_ready, r_a.structural_ready);
        assert_eq!(r_b.overall_ready, r_b.structural_ready);
    }

    #[test]
    fn non_directory_repo_path_structural_fail() {
        // e.g. `eg doctor file.rs` — exists as a file but is not a directory.
        let obs = Observations {
            repo_path_is_dir: false,
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(
            !report.structural_ready,
            "a non-directory path is not ready"
        );
        let c = find_check(&report, CheckId::RepositoryPath).unwrap();
        assert_eq!(c.status, CheckStatus::Fail);
        assert_eq!(c.requirement, Requirement::Required);
        assert_eq!(c.gate, Gate::Structural);
    }

    // ── Fixtures: required failures (exit 1) ──────────────────────────────────

    #[test]
    fn missing_git_structural_fail() {
        let obs = Observations {
            git_available: false,
            is_git_repo: false,
            git_history_readable: false,
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(!report.structural_ready);
        let c = find_check(&report, CheckId::GitAvailable).unwrap();
        assert_eq!(c.status, CheckStatus::Fail);
        assert_eq!(c.requirement, Requirement::Required);
        assert_eq!(c.gate, Gate::Structural);
    }

    #[test]
    fn non_git_history_required_structural_fail() {
        let obs = Observations {
            is_git_repo: false,
            git_history_readable: false,
            require_history: true,
            ..ready_obs_structural()
        };
        let cfg = DoctorConfig {
            require_history: true,
            ..default_config()
        };
        let report = build_report(&cfg, &obs);
        assert!(!report.structural_ready);
        let c = find_check(&report, CheckId::GitHistoryReadable).unwrap();
        assert_eq!(c.status, CheckStatus::Fail);
        assert_eq!(c.requirement, Requirement::Required);
        assert_eq!(c.gate, Gate::Structural);
    }

    #[test]
    fn non_git_history_optional_structural_ready() {
        let obs = Observations {
            is_git_repo: false,
            git_history_readable: false,
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(
            report.structural_ready,
            "history optional → structural still ready"
        );
        let c = find_check(&report, CheckId::GitHistoryReadable).unwrap();
        assert_eq!(c.status, CheckStatus::Fail);
        assert_eq!(c.requirement, Requirement::Optional);
    }

    #[test]
    fn unwritable_out_structural_fail() {
        let obs = Observations {
            out_writable: false,
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(!report.structural_ready);
        let c = find_check(&report, CheckId::OutputPathWritable).unwrap();
        assert_eq!(c.status, CheckStatus::Fail);
        assert_eq!(c.requirement, Requirement::Required);
    }

    #[test]
    fn unwritable_data_dir_structural_fail() {
        let obs = Observations {
            data_dir_writable: false,
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(!report.structural_ready);
        let c = find_check(&report, CheckId::DataDirWritable).unwrap();
        assert_eq!(c.status, CheckStatus::Fail);
        assert_eq!(c.requirement, Requirement::Required);
    }

    #[test]
    fn a_store_of_an_older_eg_blocks_structural() {
        let obs = Observations {
            embedded_open_block: Some("a store of an older eg".to_owned()),
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(!report.structural_ready);
        let c = find_check(&report, CheckId::EmbeddedStoreOpenable).unwrap();
        assert_eq!(c.status, CheckStatus::Fail);
        assert_eq!(c.requirement, Requirement::Required);
        assert_eq!(c.gate, Gate::Structural);
        assert_eq!(c.remediation.as_deref(), Some("a store of an older eg"));
    }

    #[test]
    fn embedded_store_check_skipped_without_adapter() {
        let obs = Observations {
            embedded_adapter_available: false,
            embedded_open_block: None,
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(
            report.structural_ready,
            "skipped check never blocks structural"
        );
        let c = find_check(&report, CheckId::EmbeddedStoreOpenable).unwrap();
        assert_eq!(c.status, CheckStatus::Skipped);
    }

    #[test]
    fn data_dir_skipped_without_embedded_adapter() {
        // Without the embedded adapter, an unwritable data dir must not block
        // structural readiness (the dry-run ingest path never uses --data-dir).
        let obs = Observations {
            embedded_adapter_available: false,
            embedded_open_block: None,
            data_dir_writable: false,
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(
            report.structural_ready,
            "data-dir is not required without the adapter"
        );
        let c = find_check(&report, CheckId::DataDirWritable).unwrap();
        assert_eq!(c.status, CheckStatus::Skipped);
    }

    // ── Fixtures: semantic-only failures (exit 0) ─────────────────────────────

    #[test]
    fn semantic_not_ready_when_embeddings_feature_disabled() {
        // A --no-default-features binary has no search by meaning, also with
        // the model in the cache.
        let obs = Observations {
            model_cache_present: true,
            embeddings_feature_enabled: false,
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(
            report.structural_ready,
            "structural unaffected by the feature gate"
        );
        assert!(!report.semantic_ready);
        let c = find_check(&report, CheckId::EmbeddingsFeatureEnabled).unwrap();
        assert_eq!(c.status, CheckStatus::Warn);
        assert_eq!(
            c.requirement,
            Requirement::Optional,
            "feature check never affects exit"
        );
        assert!(report.next_command.contains("features"));
    }

    #[test]
    fn offline_without_cache_semantic_not_ready_exit_0() {
        let obs = Observations {
            hf_offline: true,
            model_cache_present: false,
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(report.structural_ready);
        assert!(!report.semantic_ready);
        let c = find_check(&report, CheckId::ModelCachePresent).unwrap();
        assert_eq!(c.status, CheckStatus::Fail);
        assert!(
            c.remediation.as_deref().unwrap_or("").contains("OFFLINE"),
            "remediation should mention offline mode"
        );
    }

    // ── Fixtures: warnings (never affect exit) ────────────────────────────────

    #[test]
    fn unreadable_cache_is_warn_not_fail() {
        let obs = Observations {
            hf_cache_readable: false,
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(report.structural_ready, "warn does not affect structural");
        let c = find_check(&report, CheckId::HfCacheReadable).unwrap();
        assert_eq!(c.status, CheckStatus::Warn);
        assert_eq!(c.requirement, Requirement::Optional);
    }

    #[test]
    fn windows_symlink_warning() {
        let obs = Observations {
            is_windows: true,
            windows_symlinks_enabled: Some(false),
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(report.structural_ready);
        let c = find_check(&report, CheckId::WindowsSymlinkSupport).unwrap();
        assert_eq!(c.status, CheckStatus::Warn);
    }

    #[test]
    fn windows_symlink_skipped_on_linux() {
        let obs = Observations {
            is_windows: false,
            windows_symlinks_enabled: None,
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        let c = find_check(&report, CheckId::WindowsSymlinkSupport).unwrap();
        assert_eq!(c.status, CheckStatus::Skipped);
    }

    // ── Network check ─────────────────────────────────────────────────────────

    #[test]
    fn no_network_flag_omits_hf_reachable() {
        let obs = Observations {
            network_checked: false,
            hf_reachable: None,
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(
            find_check(&report, CheckId::HfReachable).is_none(),
            "HfReachable should not appear without --network"
        );
    }

    #[test]
    fn network_flag_includes_hf_reachable() {
        let obs = Observations {
            network_checked: true,
            hf_reachable: Some(true),
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        let c = find_check(&report, CheckId::HfReachable).unwrap();
        assert_eq!(c.status, CheckStatus::Pass);
    }

    // ── Canonical ordering + determinism ──────────────────────────────────────

    #[test]
    fn checks_are_sorted_by_check_id_discriminant() {
        let report = build_report(&default_config(), &ready_obs_semantic());
        let ids: Vec<CheckId> = report.checks.iter().map(|c| c.id).collect();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted, "checks must be sorted by CheckId");
    }

    #[test]
    fn deterministic_five_repetitions() {
        let obs = ready_obs_semantic();
        let cfg = default_config();
        let r0 = build_report(&cfg, &obs);
        let s0 = serde_json::to_string_pretty(&r0).unwrap();
        for _ in 1..5 {
            let r = build_report(&cfg, &obs);
            let s = serde_json::to_string_pretty(&r).unwrap();
            assert_eq!(
                s0, s,
                "serialised report must be byte-identical across runs"
            );
        }
    }

    // ── Secret safety ─────────────────────────────────────────────────────────

    #[test]
    fn report_never_contains_fake_secret() {
        let fake_secret = "hf_FAKE_SECRET_TOKEN_SHOULD_NOT_APPEAR_abc123";
        let obs = ready_obs_semantic();
        let report = build_report(&default_config(), &obs);
        let json = serde_json::to_string_pretty(&report).unwrap();
        assert!(
            !json.contains(fake_secret),
            "serialised report must not contain secret-bearing values"
        );
    }

    #[test]
    fn report_schema_version_is_set() {
        let report = build_report(&default_config(), &ready_obs_structural());
        assert_eq!(report.schema_version, DOCTOR_SCHEMA_VERSION);
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&report).unwrap()).unwrap();
        assert_eq!(v["schema_version"], 2);
    }

    // ── next_command ──────────────────────────────────────────────────────────

    #[test]
    fn next_command_guides_to_git_install_when_git_missing() {
        let obs = Observations {
            git_available: false,
            is_git_repo: false,
            git_history_readable: false,
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(
            report.next_command.contains("git"),
            "next_command should mention git"
        );
    }

    #[test]
    fn next_command_all_ready_suggests_init() {
        let report = build_report(&default_config(), &ready_obs_semantic());
        assert!(
            report.next_command.starts_with("eg init"),
            "next_command for ready env should suggest init: {}",
            report.next_command
        );
    }

    #[test]
    fn next_command_offline_model_missing_says_unset_offline() {
        let obs = Observations {
            hf_offline: true,
            model_cache_present: false,
            ..ready_obs_structural()
        };
        let report = build_report(&default_config(), &obs);
        assert!(
            report.next_command.contains("HF_HUB_OFFLINE"),
            "offline next_command must tell the operator to clear offline mode first: {}",
            report.next_command
        );
    }
}
