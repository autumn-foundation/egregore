//! `eg init`: from a repository to a store in one command (issue #229).
//!
//! It is [`engine_refresh::refresh`] for a store that can be missing, with the
//! report of a first start (`docs/cli/init.md`).
//!
//! Exit codes:
//! - `0`: the store has the repository.
//! - `1`: it failed. The commits before the failure are in the store.
//! - `2` ([`INIT_REFUSED_EXIT_CODE`]): refused before anything was written.
//! - `3` ([`INIT_ALREADY_CURRENT_EXIT_CODE`]): nothing changed.

use super::*;

/// The exit code when nothing changed since the last call (issue #229).
pub(crate) const INIT_ALREADY_CURRENT_EXIT_CODE: i32 = 3;

/// The exit code of a refusal, which leaves the store as it is.
pub(crate) const INIT_REFUSED_EXIT_CODE: i32 = 2;

/// What `eg init` was asked.
#[derive(Clone)]
pub(crate) struct InitArgs {
    /// The repository.
    pub repo_path: PathBuf,
    /// `--data-dir`, before that of `egregore.toml`.
    pub data_dir: Option<PathBuf>,
    /// The format of the report.
    pub format: OutputFormat,
    /// The identity of the repository, before that of `egregore.toml`.
    pub repo_id_override: Option<String>,
    /// `--raw-literals`, which the store refuses.
    pub raw_literals: bool,
    /// The history has only the N most recent commits (issue #519).
    pub max_commits: Option<String>,
    /// The history begins at this RFC 3339 time.
    pub since: Option<String>,
    /// The history begins after this commit.
    pub from: Option<String>,
    /// The history ends with this commit.
    pub to: Option<String>,
    /// Makes the store encrypted (issue #54).
    pub encrypted: bool,
    /// The key file of `--encrypted`.
    pub key_file: Option<PathBuf>,
    /// The variable with the passphrase of the key file.
    pub passphrase_env: Option<String>,
}

/// Lifecycle of one bootstrap stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum StageStatus {
    Completed,
    Skipped,
}

impl StageStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Skipped => "skipped",
        }
    }
}

/// Machine-readable outcome of one `eg init` stage.
#[derive(Debug, Clone, Serialize)]
struct StageReport {
    name: &'static str,
    status: StageStatus,
    /// Records the stage produced (scan stages) or attempted (ingest stages).
    records: Option<usize>,
    /// The skip reason, or the failure message.
    detail: Option<String>,
}

impl StageReport {
    const fn completed(name: &'static str, records: usize) -> Self {
        Self {
            name,
            status: StageStatus::Completed,
            records: Some(records),
            detail: None,
        }
    }

    const fn skipped(name: &'static str, reason: String) -> Self {
        Self {
            name,
            status: StageStatus::Skipped,
            records: None,
            detail: Some(reason),
        }
    }
}

/// Overall bootstrap outcome carried by the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum InitStatus {
    Rebuilt,
    AlreadyCurrent,
    Partial,
}

impl InitStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Rebuilt => "rebuilt",
            Self::AlreadyCurrent => "already_current",
            Self::Partial => "partial",
        }
    }
}

/// Queryability of the store the bootstrap left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum StoreState {
    /// Every attempted stage completed; the store answers structural and
    /// semantic queries as requested.
    Complete,
    /// Semantics were requested but skipped or failed: the store answers
    /// structural queries (`query symbol`, `query context`) but not semantic
    /// ones. The report's `semantics.skipped_reason` names why.
    StructuralOnly,
    /// The history stage was skipped or failed: the tree is fully indexed but
    /// temporal history is absent or incomplete.
    PartialHistory,
}

impl StoreState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::StructuralOnly => "structural_only",
            Self::PartialHistory => "partial_history",
        }
    }
}

/// Machine-readable bootstrap report printed by `eg init` (issue #229).
///
/// `--format json` prints this struct pretty-printed on stdout;
/// `--format text` renders the same fields as human-readable lines. Both carry
/// the repository identity, per-domain record counts, semantic state, and the
/// indexed source snapshot/commit tip, so a caller can verify what was built
/// without a follow-up command.
#[derive(Debug, Clone, Serialize)]
struct InitReport {
    command: &'static str,
    status: InitStatus,
    repository: InitRepository,
    data_dir: String,
    stages: Vec<StageReport>,
    records: InitRecordCounts,
    semantics: InitSemantics,
    snapshot: InitSnapshot,
    store_state: StoreState,
}

/// Repository identity block of the bootstrap report.
#[derive(Debug, Clone, Serialize)]
struct InitRepository {
    id: String,
    identity_source: String,
    path: String,
}

/// Record counts block of the bootstrap report.
#[derive(Debug, Clone, Serialize)]
struct InitRecordCounts {
    total: usize,
    per_domain: BTreeMap<String, usize>,
}

/// Semantic state block of the bootstrap report.
#[derive(Debug, Clone, Serialize)]
struct InitSemantics {
    present: bool,
    skipped_reason: Option<String>,
}

/// Source snapshot block of the bootstrap report: the commit tip indexed and
/// whether the tree was dirty when scanned.
///
/// `head` is the bare commit SHA for Git repositories (`"no_git"` /
/// `"unborn_head"` when there is no commit to name, `"unknown"` when the
/// store carries no snapshot at all) — machine-readable without parsing.
#[derive(Debug, Clone, Serialize)]
struct InitSnapshot {
    head: String,
    dirty: bool,
}

/// Renders a [`SnapshotHead`] for the machine-readable bootstrap report: the
/// bare SHA for commits, the stable variant names otherwise.
#[cfg(feature = "embedded-aletheiadb")]
fn snapshot_head_string(head: &SnapshotHead) -> String {
    match head {
        SnapshotHead::Commit { sha } => sha.clone(),
        SnapshotHead::NoGit => "no_git".to_owned(),
        SnapshotHead::UnbornHead => "unborn_head".to_owned(),
    }
}

/// Makes or updates the store, and prints the report.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn init_cmd(args: &InitArgs) -> Result<()> {
    if !args.repo_path.is_dir() {
        anyhow::bail!(
            "repository path is not a directory: {}",
            args.repo_path.display()
        );
    }
    let data_dir = resolve_data_dir(args.data_dir.as_deref());
    if !engine_write::is_or_becomes_new(&data_dir) {
        let message = format!(
            "{} has other files, or a store of the old layout: name a new directory. \
             The code comes from Git again. For the reports, see docs/cli/init.md",
            data_dir.display()
        );
        refuse_init("not_a_new_store", &message);
    }
    // The identity can come from `egregore.toml` alone. The report names the
    // one that the store has.
    let mut scan_args = resolve_scan_args(args.repo_id_override.clone(), args.raw_literals);
    scan_args.max_commits.clone_from(&args.max_commits);
    scan_args.since.clone_from(&args.since);
    scan_args.from_rev.clone_from(&args.from);
    scan_args.to_rev.clone_from(&args.to);
    preflight_history_window(&args.repo_path, &scan_args);
    prepare_encryption(args, &data_dir);
    let args = &InitArgs {
        repo_id_override: scan_args.repo_id_override,
        ..args.clone()
    };
    init_new_store(args, &data_dir)
}

/// Says in an empty directory that its store is encrypted, before the store
/// opens. An encrypted store stays as it is.
#[cfg(feature = "embedded-aletheiadb")]
fn prepare_encryption(args: &InitArgs, data_dir: &Path) {
    if !args.encrypted {
        if args.key_file.is_some() || args.passphrase_env.is_some() {
            refuse_init(
                "invalid_encryption_options",
                "--key-file and --passphrase-env need --encrypted",
            );
        }
        return;
    }
    let passphrase = args.passphrase_env.as_deref();
    let prepared = crate::encrypted_store::prepare_encrypted_store(
        data_dir,
        args.key_file.as_deref(),
        passphrase,
    );
    if let Err(error) = prepared {
        refuse_init(error.code(), &error.to_string());
    }
}

/// Prints why nothing was done, and ends.
#[cfg(feature = "embedded-aletheiadb")]
fn refuse_init(code: &str, message: &str) -> ! {
    eprintln!(
        "{}",
        serde_json::json!({ "code": code, "message": message })
    );
    process::exit(INIT_REFUSED_EXIT_CODE);
}

/// `eg init` of a store of the new kind: what `eg refresh` does, for a store
/// that can be empty, with the report of a bootstrap.
#[cfg(feature = "embedded-aletheiadb")]
fn init_new_store(args: &InitArgs, data_dir: &Path) -> Result<()> {
    let is_first = !engine_write::is_new(data_dir);
    let identity =
        identity::compute_repository_identity(&args.repo_path, args.repo_id_override.as_deref());
    let no_history = git_history_preflight(&args.repo_path).err();
    let newest = if no_history.is_none() {
        window_of_main_line(args)?
    } else {
        None
    };
    eprintln!("init: reading the repository and its history\u{2026}");
    let refreshed = engine_refresh::refresh(&RefreshOptions {
        repo_path: args.repo_path.clone(),
        data_dir: data_dir.to_path_buf(),
        #[cfg(feature = "embeddings")]
        embed: false,
        raw_literals: args.raw_literals,
        history: true,
        newest,
        repo_id_override: args.repo_id_override.clone(),
    })
    .context("eg init: the store cannot be made")?;
    let is_current = !is_first && refreshed.ingest_attempted == 0;
    let history = no_history.as_ref().map_or_else(
        || StageReport::completed("history", refreshed.history.processed_commits),
        |why| StageReport::skipped("history", format!("{}: {}", why.code, why.message)),
    );
    let tree = StageReport::completed("tree", refreshed.rebuilt_count + refreshed.reused_count);
    let (head, dirty) = identity::working_tree_snapshot_excluding(
        &args.repo_path,
        &store_exclusions_including_egregore(&args.repo_path, &[Some(data_dir)]),
    );
    let report = InitReport {
        command: "init",
        status: match (is_current, &no_history) {
            (true, _) => InitStatus::AlreadyCurrent,
            (_, Some(_)) => InitStatus::Partial,
            _ => InitStatus::Rebuilt,
        },
        repository: repository_block(&identity, &args.repo_path),
        data_dir: data_dir.display().to_string(),
        stages: if is_current {
            Vec::new()
        } else {
            vec![history, tree]
        },
        records: count_new_store(data_dir)?,
        semantics: InitSemantics {
            // The command that searches makes the vectors, so none are here.
            present: cfg!(feature = "embeddings"),
            skipped_reason: (!cfg!(feature = "embeddings"))
                .then(|| "binary built without the embeddings feature".to_owned()),
        },
        snapshot: InitSnapshot {
            head: snapshot_head_string(&head),
            dirty,
        },
        store_state: match (&no_history, cfg!(feature = "embeddings")) {
            (Some(_), _) => StoreState::PartialHistory,
            (None, false) => StoreState::StructuralOnly,
            (None, true) => StoreState::Complete,
        },
    };
    print_report(&report, args.format)?;
    if is_current {
        process::exit(INIT_ALREADY_CURRENT_EXIT_CODE);
    }
    Ok(())
}

/// How many nodes a store of the new kind has, by domain.
#[cfg(feature = "embedded-aletheiadb")]
fn count_new_store(data_dir: &Path) -> Result<InitRecordCounts> {
    let store = engine_read::open_to_read(data_dir)?;
    let said = crate::engine::tools::inspect_store(&store)
        .with_context(|| format!("failed to count store {}", data_dir.display()))?;
    let count = |value: &serde_json::Value| {
        usize::try_from(value.as_u64().unwrap_or_default()).unwrap_or(usize::MAX)
    };
    let mut per_domain: BTreeMap<String, usize> = BTreeMap::new();
    for (version, many) in said["schema_versions"].as_object().into_iter().flatten() {
        let domain = match version.split(':').next().unwrap_or_default() {
            "codegraph" => "code",
            other => other,
        };
        *per_domain.entry(domain.to_owned()).or_default() += count(many);
    }
    Ok(InitRecordCounts {
        total: count(&said["records"]),
        per_domain,
    })
}

/// How many commits of the main line the window of `args` has. No answer is
/// the whole history.
///
/// The store has each commit from its first one to `HEAD`, so a window that
/// ends before `HEAD` is refused.
#[cfg(feature = "embedded-aletheiadb")]
fn window_of_main_line(args: &InitArgs) -> Result<Option<usize>> {
    let git = |words: &[&str]| -> Result<String> {
        let mut command = crate::git_command::git();
        command.arg("-C").arg(&args.repo_path);
        command.env("GIT_OPTIONAL_LOCKS", "0").args(words);
        let output = command.output().context("failed to run git")?;
        anyhow::ensure!(
            output.status.success(),
            "git {words:?} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    if let Some(to) = args.to.as_deref() {
        let end = git(&["rev-parse", "--verify", &format!("{to}^{{commit}}")])?;
        if end != git(&["rev-parse", "HEAD"])? {
            let message = "the store has the history up to HEAD: check out the commit at which \
                           it has to end, or leave out --to";
            let error =
                serde_json::json!({ "code": "window_ends_before_head", "message": message });
            eprintln!("{error}");
            process::exit(INIT_REFUSED_EXIT_CODE);
        }
    }
    let count = |words: &[&str]| -> Result<Option<usize>> {
        let all = ["rev-list", "--count", "--first-parent"];
        let many = git(&[&all[..], words].concat())?;
        // A window can have commits, and none of them on the main line.
        Ok(Some(
            many.parse::<usize>().context("git gave no number")?.max(1),
        ))
    };
    match (&args.max_commits, &args.since, &args.from) {
        (Some(most), ..) => Ok(Some(most.parse().context("--max-commits is no number")?)),
        (_, Some(since), _) => count(&[&format!("--since-as-filter={since}"), "HEAD", "--"]),
        (.., Some(from)) => count(&["HEAD", &format!("^{from}"), "--"]),
        _ => Ok(None),
    }
}

/// Refuses (exit 2, nothing written) a history window that does not parse,
/// conflicts, or resolves to no commits (issue #519), with the same
/// single-line JSON diagnostic `eg scan-history` prints. A repository whose
/// history stage would be skipped anyway (not a Git checkout, no commits) is
/// not refused here: the stage records its own skip reason.
#[cfg(feature = "embedded-aletheiadb")]
fn preflight_history_window(repo_path: &Path, scan_args: &ResolvedScanArgs) {
    let refuse = |code: &str, message: &str| -> ! {
        let diag = serde_json::json!({ "code": code, "message": message });
        eprintln!("{}", serde_json::to_string(&diag).unwrap_or_default());
        process::exit(INIT_REFUSED_EXIT_CODE);
    };
    let window = match crate::history::HistoryWindow::from_flags(
        scan_args.max_commits.as_deref(),
        scan_args.since.as_deref(),
        scan_args.from_rev.clone(),
        scan_args.to_rev.clone(),
    ) {
        Ok(window) => window,
        Err(crate::error::CodegraphError::HistoryWindow { code, message }) => {
            refuse(code, &message)
        }
        Err(error) => refuse("invalid_window", &error.to_string()),
    };
    if matches!(window, crate::history::HistoryWindow::Full)
        || git_history_preflight(repo_path).is_err()
    {
        return;
    }
    match crate::history::preflight_window(repo_path, &window) {
        Ok(()) => {}
        Err(crate::error::CodegraphError::HistoryWindow { code, message }) => {
            refuse(code, &message)
        }
        Err(error) => refuse("invalid_window", &error.to_string()),
    }
}

/// Machine-readable preflight outcome for the Git history stage.
struct HistoryPreflight {
    code: &'static str,
    message: String,
}

/// Mirrors the three checks at the top of [`scan_history`]
/// (git available, is a git repo, history readable) with identical diagnostic
/// codes — but returns them instead of exiting, so `eg init` can record the
/// skip and keep bootstrapping the tree store (issue #229's partial-failure
/// contract). `scan_history` is only called after this passes, so its own
/// `process::exit(2)` preflights are unreachable from `init`.
///
/// The history-window validation inside `scan_history` runs earlier, in
/// [`preflight_history_window`], so a bad `--max-commits`/`--since`/`--from`
/// refuses before the tree stages write anything.
#[cfg(feature = "embedded-aletheiadb")]
fn git_history_preflight(repo_path: &Path) -> std::result::Result<(), HistoryPreflight> {
    let git_available = crate::git_command::git()
        .arg("--version")
        .stdout(process::Stdio::null())
        .stderr(process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !git_available {
        return Err(HistoryPreflight {
            code: "git_unavailable",
            message: "git command not found in PATH".to_owned(),
        });
    }

    let is_git_repo = crate::git_command::git()
        .args(["-c", "core.excludesFile="])
        .arg("-C")
        .arg(repo_path)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["rev-parse", "--git-dir"])
        .stdout(process::Stdio::null())
        .stderr(process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !is_git_repo {
        return Err(HistoryPreflight {
            code: "not_a_git_repository",
            message: format!("path is not a git repository: {}", repo_path.display()),
        });
    }

    let git_history_readable = crate::git_command::git()
        .args(["-c", "core.excludesFile="])
        .arg("-C")
        .arg(repo_path)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["log", "-1"])
        .stdout(process::Stdio::null())
        .stderr(process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !git_history_readable {
        return Err(HistoryPreflight {
            code: "git_history_unreadable",
            message: "git history is not readable (e.g. repository has no commits)".to_owned(),
        });
    }

    Ok(())
}

/// Builds the report's repository identity block.
#[cfg(feature = "embedded-aletheiadb")]
fn repository_block(identity: &identity::RepositoryIdentity, repo_path: &Path) -> InitRepository {
    let identity_source = serde_json::to_value(identity.payload.identity_source)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned());
    InitRepository {
        id: identity.id.clone(),
        identity_source,
        path: repo_path.display().to_string(),
    }
}

/// Prints the bootstrap report: pretty JSON for `--format json`, stable
/// human-readable lines for `--format text`.
#[cfg(feature = "embedded-aletheiadb")]
fn print_report(report: &InitReport, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).context("failed to serialize init report")?
            );
        }
        OutputFormat::Text => {
            println!("init: {}", report.status.as_str());
            println!(
                "repository: {} ({})",
                report.repository.id, report.repository.identity_source
            );
            println!("data_dir: {}", report.data_dir);
            for stage in &report.stages {
                use std::fmt::Write as _;
                let mut line = format!("stage {}: {}", stage.name, stage.status.as_str());
                if let Some(records) = stage.records {
                    let _ = write!(line, " (records: {records})");
                }
                if let Some(detail) = &stage.detail {
                    let _ = write!(line, " — {detail}");
                }
                println!("{line}");
            }
            println!("records: {} total", report.records.total);
            for (domain, count) in &report.records.per_domain {
                println!("  domain {domain}: {count}");
            }
            if report.semantics.present {
                println!("semantics: present");
            } else {
                println!("semantics: absent");
            }
            if let Some(reason) = &report.semantics.skipped_reason {
                println!("semantics_skipped_reason: {reason}");
            }
            println!(
                "snapshot: {} (dirty: {})",
                report.snapshot.head, report.snapshot.dirty
            );
            println!("store_state: {}", report.store_state.as_str());
        }
    }
    Ok(())
}

/// Anti-drift: `eg init` is neither a query lane nor a capture lane, so it
/// carries its own doc-coverage contract (issue #229): `docs/cli/init.md`
/// must exist and must name the `init` command.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_doc_exists_and_names_the_lane() {
        let doc = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/cli/init.md");
        let body = std::fs::read_to_string(&doc)
            .unwrap_or_else(|_| panic!("docs/cli/init.md must exist for the `init` command"));
        assert!(
            body.contains("eg init"),
            "docs/cli/init.md must document the `eg init` command"
        );
    }

    #[test]
    fn init_exit_codes_are_documented() {
        let doc = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/cli/init.md");
        let body = std::fs::read_to_string(&doc).expect("docs/cli/init.md must exist");
        let lowered = body.to_lowercase();
        for needle in ["already_current", "exit code", "**3**"] {
            assert!(
                lowered.contains(needle),
                "docs/cli/init.md must document the already-current exit code"
            );
        }
        assert_eq!(
            INIT_ALREADY_CURRENT_EXIT_CODE, 3,
            "the already-current exit code is a stable contract"
        );
        assert_eq!(
            INIT_REFUSED_EXIT_CODE, 2,
            "the refused-before-writing exit code is a stable contract"
        );
    }
}
