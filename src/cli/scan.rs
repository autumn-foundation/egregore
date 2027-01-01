use super::*;
use crate::error::CodegraphError;

/// Scan a repository and write graph JSONL, resolving flags against the
/// checked-in `egregore.toml` (issue #261).
///
/// A config-pinned `scan.transaction_time` governs the whole scan instant —
/// transaction time, coverage-generation stamp, and `producer_started_at` — so
/// two runs sharing the checked-in config produce byte-for-byte identical
/// graph JSONL. With no pin the historical wall-clock path runs, unchanged.
pub(crate) fn scan(repo_path: &Path, out: &Path, args: &ResolvedScanArgs) -> Result<()> {
    let _scope_note = note_scan_scope();
    // Exclude the graph output and any in-tree egregore store from the dirty probe
    // (PR #186 E/FF1): a pre-existing graph.jsonl or .egregore data-dir from a
    // previous workflow must not stamp `dirty = true` on the new scan output.
    let exclusions = store_exclusions_including_egregore(repo_path, &[Some(out)]);
    let mut scan = crate::scan_repository_to_write(
        repo_path,
        args.transaction_time.as_deref(),
        args.repo_id_override.as_deref(),
        &exclusions,
    )
    .with_context(|| format!("failed to scan repository {}", repo_path.display()))?;

    let repo_identity =
        identity::compute_repository_identity(repo_path, args.repo_id_override.as_deref());
    let (repository_id, _) = crate::repository_record_from_identity(&repo_identity);

    // Redaction reads the text of nodes only, so the call edges that are still
    // to be built need none.
    let mut records = scan.graph.into_records();
    crate::redaction::redact_code_graph(&mut records, args.raw_literals, &repository_id);
    scan.graph = Graph::from_records(records);

    print_scan_coverage(&scan.graph);

    let lines = scan
        .into_jsonl_lines()
        .context("failed to serialize graph JSONL")?;
    crate::jsonl_sort::write_lines(out, &lines)
        .with_context(|| format!("failed to write graph JSONL to {}", out.display()))?;
    drop(lines);
    // Producer-side sidecar build (issue #447): the graph just written is
    // the artifact targeted `--graph` queries will read, so build its
    // `<out>.idx` here instead of leaving every query to cold-scan until
    // someone remembers `eg index`. Best-effort (warning on failure) and
    // suppressible with `--no-index`.
    auto_build_sidecar_index_unless(out, args.no_index);
    Ok(())
}

/// Prints the deterministic human-readable scan-coverage summary to stderr
/// (issue #135), reading it back from the single `ScanCoverage` graph node so
/// the printed summary and the persisted graph fact share one source of truth.
///
/// Only emitted when coverage is complete (the Git-tracked-files walk): the
/// non-Git filesystem-walk fallback has no walked/skipped denominator, so it
/// stays silent rather than print a misleading partial tally — preserving the
/// empty-stderr contract for non-Git fixture scans. The machine-readable form
/// always rides in the JSONL as the `ScanCoverage` node.
fn print_scan_coverage(graph: &Graph) {
    let Some(coverage) = graph
        .records()
        .iter()
        .find_map(crate::ir::GraphRecord::scan_coverage)
    else {
        return;
    };
    if !coverage.coverage_complete {
        return;
    }
    let skipped_total: usize = coverage.skipped_by_extension.values().sum();
    eprintln!(
        "scan coverage: {} files walked, {} indexed, {} skipped",
        coverage.files_walked, coverage.files_indexed, skipped_total
    );
    if !coverage.skipped_by_extension.is_empty() {
        let skipped = coverage
            .skipped_by_extension
            .iter()
            .map(|(ext, count)| {
                let label = if ext.is_empty() { "(no-ext)" } else { ext };
                format!("{label}: {count}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!("  skipped by extension: {skipped}");
    }
    eprintln!(
        "indexed languages: {}",
        coverage.indexed_languages.join(", ")
    );
}

/// Prints the single-line machine-readable JSON diagnostic for a CLI-level
/// failure (issues #224 / #256) and exits non-zero without writing partial
/// output.
fn exit_with_diagnostic(code: &'static str, message: &str) -> ! {
    let diag = serde_json::json!({ "code": code, "message": message });
    eprintln!("{}", serde_json::to_string(&diag).unwrap_or_default());
    std::process::exit(2);
}

/// The frontier that a `scan-history` resume goes on from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ResumeFrom<'a> {
    /// A full replay (`--resume-from`).
    History(&'a Path),
    /// A full replay or a `--max-commits` window (`--extend-window`).
    HistoryOrWindow(&'a Path),
}

pub(crate) fn scan_history(
    repo_path: &Path,
    out: &Path,
    args: &ResolvedScanArgs,
    resume_from: Option<ResumeFrom<'_>>,
) -> Result<()> {
    let _scope_note = note_scan_scope();

    // Issue #256: validate the commit window before any repository or output
    // work, so a conflicting or unparseable window fails with the single-line
    // JSON diagnostic and never a partial output.
    let window = match HistoryWindow::from_flags(
        args.max_commits.as_deref(),
        args.since.as_deref(),
        args.from_rev.clone(),
        args.to_rev.clone(),
    ) {
        Ok(window) => window,
        Err(CodegraphError::HistoryWindow { code, message }) => {
            exit_with_diagnostic(code, &message)
        }
        Err(err) => return Err(err.into()),
    };

    // Issue #224: resuming from a frontier and bounding the replay with a
    // window are mutually exclusive — a bounded store is not a valid resume
    // frontier. Fail before any repository or output work.
    if resume_from.is_some() && !matches!(window, HistoryWindow::Full) {
        exit_with_diagnostic(
            "resume_with_window",
            "--resume-from cannot be combined with a commit window (--max-commits, --since, --from, or --to); resume from a full-history frontier",
        );
    }

    // AC5: Verify git is available in PATH.
    let git_available = crate::git_command::git()
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !git_available {
        let diag = serde_json::json!({
            "code": "git_unavailable",
            "message": "git command not found in PATH"
        });
        eprintln!("{}", serde_json::to_string(&diag).unwrap_or_default());
        std::process::exit(2);
    }

    // AC5: Verify the path is a git repository.
    let is_git_repo = crate::git_command::git()
        .args(["-c", "core.excludesFile="])
        .arg("-C")
        .arg(repo_path)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["rev-parse", "--git-dir"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !is_git_repo {
        let diag = serde_json::json!({
            "code": "not_a_git_repository",
            "message": format!("path is not a git repository: {}", repo_path.display())
        });
        eprintln!("{}", serde_json::to_string(&diag).unwrap_or_default());
        std::process::exit(2);
    }

    // AC5: Verify the git history is readable (has at least one commit).
    let git_history_readable = crate::git_command::git()
        .args(["-c", "core.excludesFile="])
        .arg("-C")
        .arg(repo_path)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["log", "-1"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !git_history_readable {
        let diag = serde_json::json!({
            "code": "git_history_unreadable",
            "message": "git history is not readable (e.g. repository has no commits)"
        });
        eprintln!("{}", serde_json::to_string(&diag).unwrap_or_default());
        std::process::exit(2);
    }

    // History replay reads only committed Git objects, so the stamped snapshot is
    // always `dirty=false` (committed HEAD state); a pre-existing in-tree output or
    // companion store cannot affect it, and no dirty-probe exclusions are needed
    // (TT1 supersedes the earlier CC1/GG1 exclusion machinery).
    //
    // Issue #256: a window that resolves to no commits (or an unresolvable
    // revision) fails with the single-line JSON diagnostic and a non-zero
    // exit; no partial output is written.
    //
    // Issue #224: `--resume-from` replays only the commits that landed after
    // the frontier's tip and merges them with the frontier's records.
    if let Some(frontier) = resume_from {
        return scan_history_resumed(repo_path, out, args, frontier);
    }

    // Issue #519: stream the replay commit by commit to disk and merge sorted
    // runs into `out`, so memory no longer grows with commits × tree size.
    // The bytes are identical to the old in-memory replay → redact →
    // `to_jsonl` sequence (pinned by test).
    match crate::history::write_repository_history_jsonl(
        repo_path,
        args.repo_id_override.as_deref(),
        &window,
        crate::history::HistoryWalk::from_first_parent(args.first_parent),
        args.raw_literals,
        out,
        crate::jsonl_sort::DEFAULT_RUN_BUDGET_BYTES,
    ) {
        Ok(_) => {}
        Err(CodegraphError::HistoryWindow { code, message }) => {
            exit_with_diagnostic(code, &message)
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!("failed to scan Git history for {}", repo_path.display())
            });
        }
    }
    // Producer-side sidecar build (issue #447), as in `scan` (a history
    // index records `has_temporal_history`; see `scan`'s note).
    auto_build_sidecar_index_unless(out, args.no_index);
    Ok(())
}

/// Incremental `scan-history --resume-from <frontier>` (issue #224).
///
/// Reads the history-replay tip recorded in the frontier, replays only the
/// commits that landed after it, and merges them with the frontier's records
/// so the output is byte-identical to a fresh full replay. Prints a
/// single-line JSON `{"processed":N,"skipped":M}` report to stderr, where
/// `processed` counts the commits read from Git in this run and `skipped`
/// counts the commits the frontier already covered.
///
/// Every failure mode prints the single-line JSON diagnostic and exits 2
/// without writing partial output: `invalid_frontier` when the frontier file
/// cannot be read or parsed as JSONL, `no_resume_point` when the frontier
/// carries no tip for this repository (a windowed replay or a plain `scan`
/// graph), `history_rewrite_detected` when the stored tip is no longer an
/// ancestor of HEAD (recovery: a full replay), and
/// `repository_identity_mismatch` when the frontier belongs to another
/// repository. A zero-new-commit resume writes nothing: `--out` is left
/// untouched while the report still prints.
fn scan_history_resumed(
    repo_path: &Path,
    out: &Path,
    args: &ResolvedScanArgs,
    frontier: ResumeFrom<'_>,
) -> Result<()> {
    let (ResumeFrom::History(frontier_path) | ResumeFrom::HistoryOrWindow(frontier_path)) =
        frontier;
    let walk = crate::history::HistoryWalk::from_first_parent(args.first_parent);
    // Issue #651: stream the frontier, so the resume holds a few fields
    // per frontier record instead of every record. It writes the bytes of
    // the in-memory resume below, which takes over only for a frontier the
    // stream cannot resume exactly.
    let resumed = if matches!(frontier, ResumeFrom::HistoryOrWindow(_)) {
        crate::history::write_extended_window_jsonl(
            repo_path,
            args.repo_id_override.as_deref(),
            frontier_path,
            args.raw_literals,
            out,
            crate::jsonl_sort::DEFAULT_RUN_BUDGET_BYTES,
        )
    } else {
        crate::history::write_resumed_history_jsonl(
            repo_path,
            args.repo_id_override.as_deref(),
            frontier_path,
            walk,
            args.raw_literals,
            out,
            crate::jsonl_sort::DEFAULT_RUN_BUDGET_BYTES,
        )
    };
    match resumed {
        Ok(crate::history::StreamedResume::Resumed { processed, skipped }) => {
            if processed > 0 {
                auto_build_sidecar_index_unless(out, args.no_index);
            }
            let report = serde_json::json!({
                "processed": processed,
                "skipped": skipped,
            });
            eprintln!("{}", serde_json::to_string(&report).unwrap_or_default());
            return Ok(());
        }
        Ok(crate::history::StreamedResume::InMemory(_)) => {}
        Err(CodegraphError::HistoryResume { code, message }) => {
            exit_with_diagnostic(code, &message)
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "failed to resume Git history scan for {}",
                    repo_path.display()
                )
            });
        }
    }
    scan_history_resumed_in_memory(repo_path, out, args, frontier_path, walk)
}

/// The in-memory resume: for a frontier of several repositories, one whose
/// chains share a commit SHA, or one written with `--raw-literals` that this
/// run redacts (`StreamedResume::InMemory`).
fn scan_history_resumed_in_memory(
    repo_path: &Path,
    out: &Path,
    args: &ResolvedScanArgs,
    frontier_path: &Path,
    walk: crate::history::HistoryWalk,
) -> Result<()> {
    let repo_identity =
        identity::compute_repository_identity(repo_path, args.repo_id_override.as_deref());
    let (repository_id, _) = crate::repository_record_from_identity(&repo_identity);

    // Read the whole frontier before any output work: `--out` may name the
    // frontier itself (a no-op resume must leave it byte-identical), and no
    // failure below may leave a partial output behind. An unreadable or
    // unparsable frontier is the machine-readable `invalid_frontier`
    // diagnostic, never a stack trace.
    let frontier = match fs::read_to_string(frontier_path) {
        Ok(frontier) => frontier,
        Err(err) => exit_with_diagnostic(
            "invalid_frontier",
            &format!(
                "cannot read resume frontier {}: {err}",
                frontier_path.display()
            ),
        ),
    };
    let prior_records = match crate::adapters::records_from_jsonl(&frontier) {
        Ok(records) => records,
        Err(err) => exit_with_diagnostic(
            "invalid_frontier",
            &format!(
                "cannot parse resume frontier {} as JSONL: {err}",
                frontier_path.display()
            ),
        ),
    };
    // The text is parsed: free it before the replay (issue #651). A
    // frontier of a long history is gigabytes, and the resume point takes
    // the parsed records without a copy.
    drop(frontier);

    let resume = match crate::into_history_resume_point(prior_records, &repository_id) {
        Ok(resume) => resume,
        Err(prior_records) => no_resume_point(&prior_records, &repository_id, frontier_path),
    };
    // A resume continues the frontier's walk, or its output would not be
    // the bytes of a fresh replay with these flags (issue #651).
    if resume.walk != walk
        && let CodegraphError::HistoryResume { code, message } =
            crate::history::walk_mismatch(frontier_path, resume.walk, walk)
    {
        exit_with_diagnostic(code, &message);
    }

    let outcome = match crate::scan_repository_history_resumed(
        repo_path,
        args.repo_id_override.as_deref(),
        resume,
    ) {
        Ok(outcome) => outcome,
        Err(CodegraphError::HistoryResume { code, message }) => {
            exit_with_diagnostic(code, &message);
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "failed to resume Git history scan for {}",
                    repo_path.display()
                )
            });
        }
    };
    let processed = outcome.processed;
    let skipped = outcome.skipped;
    let graph = resumed_history_graph(outcome, &repository_id, args.raw_literals);

    let lines = graph
        .into_jsonl_lines()
        .context("failed to serialize history graph JSONL")?;
    // A zero-new-commit resume is a no-op: the frontier already holds the
    // converged record set, so `--out` is left untouched — never truncated or
    // rewritten, preserving its mtime — while the processed/skipped report
    // below still prints.
    if processed > 0 {
        crate::jsonl_sort::write_lines(out, &lines)
            .with_context(|| format!("failed to write history graph JSONL to {}", out.display()))?;
        drop(lines);
        // The graph was rewritten, so refresh its sidecar too (issue
        // #447). The zero-new-commit path above writes nothing and builds
        // nothing: `--out` — and any sidecar state — stays untouched,
        // exactly like the graph itself.
        auto_build_sidecar_index_unless(out, args.no_index);
    }

    let report = serde_json::json!({
        "processed": processed,
        "skipped": skipped,
    });
    eprintln!("{}", serde_json::to_string(&report).unwrap_or_default());
    Ok(())
}

/// Exits with the diagnostic for a frontier with no resume point for
/// `repository_id`: a foreign frontier, or one with no tip at all.
fn no_resume_point(prior_records: &[GraphRecord], repository_id: &str, frontier_path: &Path) -> ! {
    // A frontier that carries tips for *other* repositories is a foreign
    // frontier, not a tipless one: report the identity mismatch rather
    // than a missing resume point.
    let tip_repos = crate::history_replay_tip_repository_ids(prior_records);
    if !tip_repos.is_empty() && !tip_repos.iter().any(|id| id == repository_id) {
        exit_with_diagnostic(
            "repository_identity_mismatch",
            &format!(
                "resume frontier {} belongs to repository {}; current repository is {repository_id}; resume points never cross repository identities",
                frontier_path.display(),
                tip_repos.join(", "),
            ),
        );
    }
    exit_with_diagnostic(
        "no_resume_point",
        &format!(
            "resume frontier {} has no history-replay tip for this repository; resume from a full scan-history output",
            frontier_path.display(),
        ),
    );
}

/// Redacts and delta-encodes a resumed replay's merged records, exactly as a
/// full replay treats each commit: redaction first (idempotent over the prior
/// records, which were redacted when the frontier was written), then the new
/// commits are delta-encoded against the frontier's tip (ADR 0009).
///
/// Shared by `eg scan-history --resume-from` and the history catch-up of
/// `eg refresh`, so both write the same bytes for the same resume.
pub(crate) fn resumed_history_graph(
    outcome: crate::history::HistoryResumeOutcome,
    repository_id: &str,
    raw_literals: bool,
) -> Graph {
    let mut records = outcome.graph.into_records();
    crate::redaction::redact_code_graph(&mut records, raw_literals, repository_id);
    let records = crate::history_delta::encode_resumed(
        records,
        repository_id,
        &outcome.prior_tip_sha,
        &outcome.new_commit_shas,
    );
    Graph::from_records(records)
}

/// Machine-readable report emitted by `eg refresh`.
///
/// All counts are integers; file lists are sorted repository-relative paths.
/// `freshness_after_refresh` reports the verdict a follow-up `eg freshness`
/// would give (the write-side counterpart to the read-only signal in issue #82).
#[cfg(feature = "embedded-aletheiadb")]
#[derive(Debug, Serialize)]
pub(crate) struct RefreshReport {
    /// Repository-relative paths of files that were re-extracted in this refresh.
    pub(crate) rebuilt_files: Vec<String>,
    /// Number of rebuilt files.
    pub(crate) rebuilt_count: usize,
    /// Repository-relative paths of files whose cached records were reused unchanged.
    pub(crate) reused_files: Vec<String>,
    /// Number of reused files.
    pub(crate) reused_count: usize,
    /// Repository-relative paths of files that were tombstoned because they no longer exist.
    pub(crate) tombstoned_files: Vec<String>,
    /// Number of tombstoned files.
    pub(crate) tombstoned_count: usize,
    /// Total records submitted to the ingest adapter.
    pub(crate) ingest_attempted: usize,
    /// Records successfully written.
    pub(crate) ingest_succeeded: usize,
    /// Records that failed to write.
    pub(crate) ingest_failed: usize,
    /// Semantic embedding state after this refresh.
    ///
    /// Always `"not_requested"`: a search by meaning makes its own vectors.
    pub(crate) embed_status: String,
    /// Freshness of the store with respect to the working tree after this refresh.
    ///
    /// The verdict `eg freshness --data-dir` would report for the rebuilt store:
    /// `"fresh"` for a clean tree at the stamped HEAD, or `"stale_dirty"` when the
    /// refresh captured uncommitted `.rs` edits (the store reflects an uncommitted
    /// state). This is the write counterpart to the read-only staleness signal
    /// (issue #82) and stays consistent with a follow-up freshness check (OO1).
    pub(crate) freshness_after_refresh: String,
    /// What the history catch-up did (auto-refresh): see
    /// `docs/cli/refresh.md#history-catch-up`.
    pub(crate) history: engine_refresh::HistoryCatchUpReport,
    /// The names that the repository had in the store before its identity
    /// changed. This refresh moved them to the identity of now.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) moved_from: Vec<String>,
}

/// A refresh refused before anything was written (exit 2).
///
/// Retrying cannot fix it, so `eg refresh --watch` stops on it too.
#[cfg(feature = "embedded-aletheiadb")]
#[derive(Debug, thiserror::Error)]
pub(crate) enum RefreshPrecondition {
    /// `--data-dir` does not exist.
    #[error("embedded store not found at {}", data_dir.display())]
    NoPriorScan {
        /// The missing data directory.
        data_dir: PathBuf,
    },
}

#[cfg(feature = "embedded-aletheiadb")]
impl RefreshPrecondition {
    /// The single-line machine-readable diagnostic `eg refresh` prints on
    /// stderr before exiting 2.
    pub(crate) fn diagnostic(&self) -> String {
        let Self::NoPriorScan { data_dir } = self;
        let message = format!(
            "embedded store not found at {}; run `eg init <repository> --data-dir {}` first",
            data_dir.display(),
            data_dir.display()
        );
        serde_json::json!({"code": "no_prior_scan", "message": message}).to_string()
    }
}

/// Everything one refresh needs; shared by `eg refresh` and every cycle of
/// `eg refresh --watch`.
#[cfg(feature = "embedded-aletheiadb")]
#[derive(Debug, Clone)]
pub(crate) struct RefreshOptions {
    /// Repository path to scan.
    pub(crate) repo_path: PathBuf,
    /// Embedded store to refresh.
    pub(crate) data_dir: PathBuf,
    /// `--embed`, which has no effect here.
    #[cfg(feature = "embeddings")]
    pub(crate) embed: bool,
    /// Keep string literals unredacted (`--raw-literals`).
    pub(crate) raw_literals: bool,
    /// Catch the store's history up to `HEAD` (off with `--no-history`).
    pub(crate) history: bool,
    /// The most commits of the main line that a first read of the history takes.
    pub(crate) newest: Option<usize>,
    /// The identity of the repository, before that of `egregore.toml`.
    pub(crate) repo_id_override: Option<String>,
}

/// Handles `eg refresh <repo_path> --data-dir <dir>`: makes the store say what
/// the repository says. The reports in it stay as they are.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn scan_refresh_cmd(options: &RefreshOptions, format: OutputFormat) -> Result<()> {
    let report = match refresh_once(options) {
        Ok(report) => report,
        Err(error) => {
            if let Some(precondition) = error.downcast_ref::<RefreshPrecondition>() {
                eprintln!("{}", precondition.diagnostic());
                process::exit(2);
            }
            return Err(error);
        }
    };
    print_refresh_report(&report, format)
}

/// Runs one refresh and returns its report without printing it.
///
/// # Errors
///
/// A [`RefreshPrecondition`] (inside the `anyhow` error) when the refresh was
/// refused before writing; any other error when the scan or the tree ingest
/// failed. A failed history catch-up is not an error here: it is reported in
/// [`RefreshReport::history`] so the tree refresh it follows still counts.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn refresh_once(options: &RefreshOptions) -> Result<RefreshReport> {
    let data_dir = options.data_dir.as_path();
    if !data_dir.exists() {
        return Err(RefreshPrecondition::NoPriorScan {
            data_dir: data_dir.to_path_buf(),
        }
        .into());
    }
    check_new_or_empty(data_dir)?;
    engine_refresh::refresh(options)
}

/// Prints a refresh report in the requested format. `json` is the pretty
/// object of `eg refresh`; [`print_refresh_report_line`] is the one-line form
/// of `eg refresh --watch`.
#[cfg(feature = "embedded-aletheiadb")]
pub(crate) fn print_refresh_report(
    refresh_report: &RefreshReport,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&refresh_report)
                    .context("failed to serialize refresh report")?
            );
        }
        OutputFormat::Text => {
            println!("rebuilt: {}", refresh_report.rebuilt_count);
            println!("reused: {}", refresh_report.reused_count);
            println!("tombstoned: {}", refresh_report.tombstoned_count);
            println!("attempted: {}", refresh_report.ingest_attempted);
            println!("succeeded: {}", refresh_report.ingest_succeeded);
            println!("failed: {}", refresh_report.ingest_failed);
            println!("embed_status: {}", refresh_report.embed_status);
            println!(
                "freshness_after_refresh: {}",
                refresh_report.freshness_after_refresh
            );
            for f in &refresh_report.rebuilt_files {
                println!("rebuilt_file: {f}");
            }
            for f in &refresh_report.reused_files {
                println!("reused_file: {f}");
            }
            for f in &refresh_report.tombstoned_files {
                println!("tombstoned_file: {f}");
            }
            println!("history: {}", refresh_report.history.status);
            for name in &refresh_report.moved_from {
                println!("moved_from: {name}");
            }
        }
    }

    Ok(())
}
