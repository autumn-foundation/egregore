//! History catch-up for `eg refresh` and `eg refresh --watch`.
//!
//! # How it works
//!
//! A store built by `eg init` holds the replayed Git history up to the commit
//! it was built at (its `HistoryReplayTip`). When `HEAD` moves on, the tree
//! refresh makes the current code current, and this module appends the new
//! commits to the history the same way `eg scan-history --resume-from` and
//! the served code feed do (ADR 0008 / ADR 0009):
//!
//! 1. Read the store's tip for this repository. No tip: the store was built
//!    without history, and nothing is replayed (`no_history`). Unless it
//!    holds a bounded replay (a `HistoryReplayWindow`), which records no tip
//!    and is never extended: `current` while a window reaches `HEAD`, else
//!    `bounded_history` with the command that adds the new commits.
//! 2. Tip equals `HEAD`: nothing to do (`current`).
//! 3. Resume from the frontier kept beside the store
//!    (`<data-dir>/history-frontier.jsonl`, written by `eg init` and by every
//!    catch-up) when its tip is the store's tip: replay only `tip..HEAD`
//!    (`advanced`). When the tip is no longer an ancestor of `HEAD` (a branch
//!    switch, rebase or force push), nothing is replayed (`diverged`): the
//!    store keeps the history it has, and a return to the old branch resumes.
//! 4. No usable frontier: replay the full history once (`bootstrapped`).
//! 5. Ingest only the lines the frontier does not already hold, with every
//!    `Repository` record given the tree refresh's source snapshot. The new
//!    `HistoryReplayTip` is written last, only after everything else, so a
//!    failed catch-up leaves the old tip and is retried. Then replace the
//!    frontier.
//!
//! An encrypted store gets no plaintext frontier beside it, so its history is
//! not caught up (`skipped_encrypted_store`).
//!
//! The catch-up never returns an error: a failure is the `failed` status with
//! a one-line message, so the tree refresh it follows still counts.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::Serialize;

use crate::adapters::EmbeddedAletheiaSink;
use crate::ir::{GraphRecord, HistoryReplayWindowPayload, SourceSnapshotPayload};

/// File name of the history frontier kept in the data directory.
pub(crate) const HISTORY_FRONTIER_FILE: &str = "history-frontier.jsonl";

/// `--no-history` was passed.
pub(crate) const HISTORY_NOT_REQUESTED: &str = "not_requested";
/// `--watch` only: `HEAD` did not move since the last refresh, so history
/// was not checked.
pub(crate) const HISTORY_HEAD_UNCHANGED: &str = "head_unchanged";
/// The store holds no history for this repository.
pub(crate) const HISTORY_NONE: &str = "no_history";
/// The store holds only a bounded history (`--max-commits`, `--since`,
/// `--from`/`--to`) that does not reach `HEAD`; nothing was replayed.
pub(crate) const HISTORY_BOUNDED: &str = "bounded_history";
/// The newest commit of the store's history already is `HEAD`.
pub(crate) const HISTORY_CURRENT: &str = "current";
/// New commits were replayed from the frontier and ingested.
pub(crate) const HISTORY_ADVANCED: &str = "advanced";
/// No usable frontier: the full history was replayed once.
pub(crate) const HISTORY_BOOTSTRAPPED: &str = "bootstrapped";
/// The store's tip is not an ancestor of `HEAD`; nothing was replayed.
pub(crate) const HISTORY_DIVERGED: &str = "diverged";
/// The store is encrypted; no plaintext frontier is kept beside it.
pub(crate) const HISTORY_SKIPPED_ENCRYPTED: &str = "skipped_encrypted_store";
/// The catch-up failed; `message` says where.
pub(crate) const HISTORY_FAILED: &str = "failed";

/// Longest `message` a report carries.
const MESSAGE_MAX_CHARS: usize = 400;

/// What one history catch-up did. Part of the `eg refresh` report.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct HistoryCatchUpReport {
    /// One of the `HISTORY_*` codes above.
    pub(crate) status: &'static str,
    /// The store's history tip after the catch-up, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tip: Option<String>,
    /// Commits read from Git in this catch-up.
    pub(crate) processed_commits: usize,
    /// History records sent to the store (lines the frontier lacked).
    pub(crate) records_written: usize,
    /// One line on why nothing was replayed, or what failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) message: Option<String>,
}

impl HistoryCatchUpReport {
    fn status(status: &'static str, tip: Option<String>, message: Option<String>) -> Self {
        Self {
            status,
            tip,
            processed_commits: 0,
            records_written: 0,
            message: message.map(|message| bounded(&message)),
        }
    }

    /// The report of a refresh run with `--no-history`.
    pub(crate) const fn not_requested() -> Self {
        Self {
            status: HISTORY_NOT_REQUESTED,
            tip: None,
            processed_commits: 0,
            records_written: 0,
            message: None,
        }
    }

    /// The report of a `--watch` refresh whose `HEAD` did not move.
    pub(crate) const fn head_unchanged() -> Self {
        Self {
            status: HISTORY_HEAD_UNCHANGED,
            tip: None,
            processed_commits: 0,
            records_written: 0,
            message: None,
        }
    }

    /// Whether a watch loop should count this catch-up as a failed cycle.
    pub(crate) fn failed(&self) -> bool {
        self.status == HISTORY_FAILED
    }
}

/// Catches the store's history up to `HEAD`. See the module docs.
pub(crate) fn catch_up_history(
    repo_path: &Path,
    data_dir: &Path,
    repo_id_override: Option<&str>,
    raw_literals: bool,
    tree_snapshot: Option<&SourceSnapshotPayload>,
) -> HistoryCatchUpReport {
    match try_catch_up(
        repo_path,
        data_dir,
        repo_id_override,
        raw_literals,
        tree_snapshot,
    ) {
        Ok(report) => report,
        Err(error) => {
            HistoryCatchUpReport::status(HISTORY_FAILED, None, Some(format!("{error:#}")))
        }
    }
}

/// Replays the whole history of `repo_path` to `out`, as `eg scan-history`
/// does by default (topo order). Answers the commits replayed.
fn replay_full_history(
    repo_path: &Path,
    repo_id_override: Option<&str>,
    raw_literals: bool,
    out: &Path,
) -> Result<usize> {
    let replay = crate::history::write_repository_history_jsonl(
        repo_path,
        repo_id_override,
        &crate::history::HistoryWindow::Full,
        crate::history::HistoryWalk::Topo,
        raw_literals,
        out,
        crate::jsonl_sort::DEFAULT_RUN_BUDGET_BYTES,
    )
    .context("failed to replay Git history")?;
    Ok(replay.commits)
}

fn try_catch_up(
    repo_path: &Path,
    data_dir: &Path,
    repo_id_override: Option<&str>,
    raw_literals: bool,
    tree_snapshot: Option<&SourceSnapshotPayload>,
) -> Result<HistoryCatchUpReport> {
    if crate::encrypted_store::read_marker(data_dir)
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .is_some()
    {
        return Ok(HistoryCatchUpReport::status(
            HISTORY_SKIPPED_ENCRYPTED,
            None,
            Some("an encrypted store keeps no plaintext history frontier beside it".to_owned()),
        ));
    }
    let identity = crate::identity::compute_repository_identity(repo_path, repo_id_override);
    let (repository_id, _) = crate::repository_record_from_identity(&identity);

    let (stored_tip, windows) = stored_history(data_dir, &repository_id)?;
    let Some(stored_tip) = stored_tip else {
        return Ok(windowed_history_report(
            &windows,
            head_sha(repo_path).as_deref(),
        ));
    };
    let Some(head) = head_sha(repo_path) else {
        return Ok(HistoryCatchUpReport::status(
            HISTORY_NONE,
            Some(stored_tip),
            Some("the repository has no HEAD commit".to_owned()),
        ));
    };
    if head == stored_tip {
        return Ok(HistoryCatchUpReport::status(
            HISTORY_CURRENT,
            Some(stored_tip),
            None,
        ));
    }

    let frontier = data_dir.join(HISTORY_FRONTIER_FILE);
    let next = tempfile::NamedTempFile::new_in(data_dir)
        .context("failed to stage the next history frontier")?;
    let resumable = frontier_tip_sha(&frontier, &repository_id).as_deref() == Some(&stored_tip);

    let (status, processed) = if resumable {
        match resume(
            repo_path,
            repo_id_override,
            raw_literals,
            &frontier,
            &repository_id,
        )? {
            Resumed::Diverged(message) => {
                return Ok(HistoryCatchUpReport::status(
                    HISTORY_DIVERGED,
                    Some(stored_tip),
                    Some(message),
                ));
            }
            Resumed::Graph { jsonl, processed } => {
                std::fs::write(next.path(), jsonl)
                    .context("failed to write the next history frontier")?;
                (HISTORY_ADVANCED, processed)
            }
        }
    } else {
        eprintln!("refresh: no history frontier for this store; replaying the full history once");
        let commits = replay_full_history(repo_path, repo_id_override, raw_literals, next.path())?;
        (HISTORY_BOOTSTRAPPED, commits)
    };

    let delta =
        tempfile::NamedTempFile::new_in(data_dir).context("failed to stage the history delta")?;
    let previous = if resumable {
        frontier.clone()
    } else {
        PathBuf::new()
    };
    let (lines, _) = crate::serve_feed::write_new_lines(&previous, next.path(), delta.path())
        .map_err(|error| anyhow::anyhow!("failed to diff the history frontier: {error}"))?;
    if let Some(snapshot) = tree_snapshot {
        super::init::align_history_snapshot(delta.path(), snapshot)?;
    }
    // The tip is published last: a catch-up that fails part way must leave
    // the old tip in the store, or the next refresh would answer `current`
    // over the missing records (PR #602 review).
    let tip_file =
        tempfile::NamedTempFile::new_in(data_dir).context("failed to stage the history tip")?;
    let tip_id = crate::history::history_replay_tip_id(&repository_id);
    let tip_lines = split_out_record(delta.path(), &tip_id, tip_file.path())?;
    let mut records_written = 0;
    if lines > tip_lines {
        records_written += ingest_history_delta(delta.path(), data_dir)?;
    }
    if tip_lines > 0 {
        records_written += ingest_history_delta(tip_file.path(), data_dir)?;
    }
    next.persist(&frontier)
        .map_err(|error| error.error)
        .context("failed to keep the history frontier")?;

    Ok(HistoryCatchUpReport {
        status,
        tip: Some(head),
        processed_commits: processed,
        records_written,
        message: None,
    })
}

enum Resumed {
    Graph { jsonl: String, processed: usize },
    Diverged(String),
}

fn resume(
    repo_path: &Path,
    repo_id_override: Option<&str>,
    raw_literals: bool,
    frontier: &Path,
    repository_id: &str,
) -> Result<Resumed> {
    let text = std::fs::read_to_string(frontier)
        .with_context(|| format!("failed to read {}", frontier.display()))?;
    let prior = crate::adapters::records_from_jsonl(&text)
        .with_context(|| format!("failed to parse {}", frontier.display()))?;
    drop(text);
    let point = crate::history_resume_point(&prior, repository_id)
        .context("the history frontier has no tip for this repository")?;
    drop(prior);
    let outcome = match crate::scan_repository_history_resumed(repo_path, repo_id_override, point) {
        Ok(outcome) => outcome,
        Err(crate::CodegraphError::HistoryResume {
            code: "history_rewrite_detected",
            ..
        }) => {
            return Ok(Resumed::Diverged(format!(
                "the store's history tip is not an ancestor of HEAD (a branch switch, rebase or force push); the store keeps the history it has, and returning to that line resumes it. To replay this line instead, delete {} and refresh",
                frontier.display()
            )));
        }
        Err(error) => return Err(error).context("failed to resume the history replay"),
    };
    let processed = outcome.processed;
    let graph = super::scan::resumed_history_graph(outcome, repository_id, raw_literals);
    let jsonl = graph
        .to_jsonl()
        .context("failed to serialize the history graph")?;
    Ok(Resumed::Graph { jsonl, processed })
}

/// The report for a store with no full-history tip. `windows` are the bounded
/// replays it holds, oldest write first.
fn windowed_history_report(
    windows: &[HistoryReplayWindowPayload],
    head: Option<&str>,
) -> HistoryCatchUpReport {
    let Some(newest) = windows.last() else {
        return HistoryCatchUpReport::status(HISTORY_NONE, None, None);
    };
    if let Some(head) = head
        && windows
            .iter()
            .any(|window| window.newest_commit_sha == head)
    {
        return HistoryCatchUpReport::status(HISTORY_CURRENT, Some(head.to_owned()), None);
    }
    let flags = window_flags(newest);
    HistoryCatchUpReport::status(
        HISTORY_BOUNDED,
        Some(newest.newest_commit_sha.clone()),
        Some(format!(
            "this store holds a bounded history, which a refresh does not extend; to add the new commits, run `eg init{flags}` again with this repository and data directory"
        )),
    )
}

/// The `eg init` flags that replay `window` again up to the current `HEAD`,
/// each with a leading space. A range's `--to` is left out: repeating it
/// would replay the same commits.
fn window_flags(window: &HistoryReplayWindowPayload) -> String {
    let max_commits = window.max_commits.map(|n| format!(" --max-commits {n}"));
    let since = window.since_instant.as_ref();
    let from = window.from_rev.as_ref();
    max_commits
        .or_else(|| since.map(|instant| format!(" --since {instant}")))
        .or_else(|| from.map(|rev| format!(" --from {rev}")))
        .unwrap_or_default()
}

/// What the store records of the history replayed for `repository_id`: the
/// tip SHA of a full replay, read by stable ID, and only when there is none,
/// the windows of the bounded ones.
fn stored_history(
    data_dir: &Path,
    repository_id: &str,
) -> Result<(Option<String>, Vec<HistoryReplayWindowPayload>)> {
    let sink = EmbeddedAletheiaSink::open(data_dir)
        .with_context(|| format!("failed to open embedded store {}", data_dir.display()))?;
    let tip = sink
        .read_back(&crate::history::history_replay_tip_id(repository_id))
        .map_err(|error| anyhow::anyhow!("failed to read the history tip: {error}"))?;
    let tip = tip
        .as_ref()
        .and_then(GraphRecord::history_replay_tip)
        .filter(|tip| tip.repository_id == repository_id)
        .map(|tip| tip.tip_sha.clone());
    let windows = if tip.is_some() {
        Vec::new()
    } else {
        sink.history_replay_windows(repository_id)
            .map_err(|error| anyhow::anyhow!("failed to read the history windows: {error}"))?
    };
    Ok((tip, windows))
}

/// The tip SHA of the frontier file, streamed: only the tip line is parsed.
fn frontier_tip_sha(frontier: &Path, repository_id: &str) -> Option<String> {
    use std::io::BufRead as _;
    let tip_id = crate::history::history_replay_tip_id(repository_id);
    let file = std::fs::File::open(frontier).ok()?;
    std::io::BufReader::new(file)
        .lines()
        .map_while(std::result::Result::ok)
        .filter(|line| line.contains(&tip_id))
        .find_map(|line| {
            let record: GraphRecord = serde_json::from_str(&line).ok()?;
            (record.id() == tip_id)
                .then(|| record.history_replay_tip().map(|tip| tip.tip_sha.clone()))
                .flatten()
        })
}

/// Moves the lines of `graph` whose record ID is `record_id` into `out`,
/// keeping every other line in place and in order. Answers the lines moved.
fn split_out_record(graph: &Path, record_id: &str, out: &Path) -> Result<usize> {
    use std::io::{BufRead as _, Write as _};
    let dir = graph.parent().unwrap_or_else(|| Path::new("."));
    let mut kept = tempfile::NamedTempFile::new_in(dir).context("failed to stage the delta")?;
    let mut moved_out = std::io::BufWriter::new(
        std::fs::File::create(out).context("failed to stage the history tip")?,
    );
    let mut moved = 0;
    {
        let mut kept_out = std::io::BufWriter::new(kept.as_file_mut());
        let input = std::io::BufReader::new(
            std::fs::File::open(graph).context("failed to read the history delta")?,
        );
        for line in input.lines() {
            let line = line.context("failed to read the history delta")?;
            let is_target = line.contains(record_id)
                && serde_json::from_str::<GraphRecord>(&line)
                    .is_ok_and(|record| record.id() == record_id);
            let sink: &mut dyn std::io::Write = if is_target {
                moved += 1;
                &mut moved_out
            } else {
                &mut kept_out
            };
            sink.write_all(line.as_bytes())
                .and_then(|()| sink.write_all(b"\n"))
                .context("failed to write the history delta")?;
        }
        kept_out
            .flush()
            .context("failed to write the history delta")?;
    }
    moved_out
        .flush()
        .context("failed to write the history tip")?;
    kept.persist(graph)
        .map_err(|error| error.error)
        .context("failed to write the history delta")?;
    Ok(moved)
}

fn head_sha(repo_path: &Path) -> Option<String> {
    let output = crate::git_command::git()
        .args(["rev-parse", "--verify", "-q", "HEAD^{commit}"])
        .current_dir(repo_path)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|sha| !sha.is_empty())
}

/// Ingests the delta file structurally, streaming when the chunked path
/// reproduces the whole-batch ingest, and answers the records written.
fn ingest_history_delta(delta: &Path, data_dir: &Path) -> Result<usize> {
    use crate::adapters::chunked::{
        ChunkedEligibility, DEFAULT_INGEST_CHUNK_RECORDS, ingest_jsonl_chunked, scan_jsonl,
    };
    let scan = scan_jsonl(delta).map_err(|error| anyhow::anyhow!("{error}"))?;
    if let Err(refusal) = crate::adapters::preflight::check_intern_estimate(scan.estimate, false) {
        anyhow::bail!(
            "ingest_capacity_exceeded: the history delta would overflow AletheiaDB's string-interner cap of {} entries",
            refusal.limit
        );
    }
    let mut sink = EmbeddedAletheiaSink::open(data_dir)
        .with_context(|| format!("failed to open embedded store {}", data_dir.display()))?;
    let report = if scan.eligibility == ChunkedEligibility::Eligible {
        ingest_jsonl_chunked(
            delta,
            &mut sink,
            crate::adapters::DanglingCitationPolicy::Quarantine,
            DEFAULT_INGEST_CHUNK_RECORDS,
            &super::ingest::report_hit_interner_cap,
        )
        .map_err(|error| anyhow::anyhow!("{error}"))?
    } else {
        let text = std::fs::read_to_string(delta).context("failed to read the history delta")?;
        let records = crate::adapters::records_from_jsonl(&text)
            .context("failed to parse the history delta")?;
        crate::adapters::ingest_records(&records, &mut sink)
    };
    if !report.is_success() {
        let first = report
            .failures
            .first()
            .map(|failure| format!("{}: {}", failure.record_id, failure.message))
            .unwrap_or_default();
        anyhow::bail!(
            "{} history records failed to write (first: {first})",
            report.failed
        );
    }
    sink.persist_indexes()
        .with_context(|| format!("failed to persist embedded store {}", data_dir.display()))?;
    Ok(report.succeeded)
}

/// One line of at most [`MESSAGE_MAX_CHARS`] characters, control characters
/// replaced: messages can carry paths read from the operator's machine.
fn bounded(text: &str) -> String {
    let line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if line.chars().count() > MESSAGE_MAX_CHARS {
        let mut cut: String = line.chars().take(MESSAGE_MAX_CHARS - 1).collect();
        cut.push('…');
        cut
    } else {
        line
    }
}

/// Keeps the frontier of a full-history `eg init` replay beside the store,
/// so the first history catch-up resumes instead of replaying everything.
///
/// Best-effort: an encrypted store gets none, and a failure only costs the
/// first catch-up a full replay. Tries a rename first (the replay is a
/// temporary file), then a copy across file systems.
pub(crate) fn keep_init_frontier(history_jsonl: &Path, data_dir: &Path) {
    if !matches!(crate::encrypted_store::read_marker(data_dir), Ok(None)) {
        return;
    }
    let frontier = data_dir.join(HISTORY_FRONTIER_FILE);
    if std::fs::rename(history_jsonl, &frontier).is_err()
        && let Err(error) = std::fs::copy(history_jsonl, &frontier)
    {
        let _ = std::fs::remove_file(&frontier);
        eprintln!(
            "init: could not keep the history frontier ({error}); the first refresh after a new commit replays the full history"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_serialize_with_stable_codes() {
        let report = HistoryCatchUpReport::not_requested();
        assert_eq!(
            serde_json::to_value(&report).expect("json"),
            serde_json::json!({
                "status": "not_requested",
                "processed_commits": 0,
                "records_written": 0
            })
        );
        assert!(!report.failed());
        let failed = HistoryCatchUpReport::status(HISTORY_FAILED, None, Some("a\nb".to_owned()));
        assert!(failed.failed());
        assert_eq!(failed.message.as_deref(), Some("a b"));
    }

    #[test]
    fn a_store_without_a_tip_reports_its_window() {
        let window = |newest: &str| HistoryReplayWindowPayload {
            window: "count".to_owned(),
            selected_commit_count: 2,
            max_commits: Some(2),
            since_instant: None,
            from_rev: None,
            to_rev: None,
            from_sha: None,
            to_sha: None,
            oldest_commit_sha: "a".to_owned(),
            newest_commit_sha: newest.to_owned(),
            first_parent: false,
        };
        assert_eq!(windowed_history_report(&[], Some("h")).status, HISTORY_NONE);
        let behind = windowed_history_report(&[window("b"), window("c")], Some("h"));
        assert_eq!(behind.status, HISTORY_BOUNDED);
        assert_eq!(behind.tip.as_deref(), Some("c"));
        assert!(
            behind
                .message
                .is_some_and(|m| m.contains("--max-commits 2"))
        );
        assert!(!windowed_history_report(&[window("b")], None).failed());
        // Any window that reaches HEAD makes the history current.
        let current = windowed_history_report(&[window("h"), window("c")], Some("h"));
        assert_eq!(current.status, HISTORY_CURRENT);
        assert_eq!(current.tip.as_deref(), Some("h"));
    }

    #[test]
    fn the_remedy_repeats_the_window_up_to_head() {
        let range = |from: Option<&str>| HistoryReplayWindowPayload {
            window: "range".to_owned(),
            selected_commit_count: 1,
            max_commits: None,
            since_instant: None,
            from_rev: from.map(str::to_owned),
            to_rev: Some("v2.0".to_owned()),
            from_sha: None,
            to_sha: Some("b".to_owned()),
            oldest_commit_sha: "a".to_owned(),
            newest_commit_sha: "b".to_owned(),
            first_parent: false,
        };
        assert_eq!(window_flags(&range(Some("v1.0"))), " --from v1.0");
        assert_eq!(window_flags(&range(None)), "");
        let since = HistoryReplayWindowPayload {
            window: "since".to_owned(),
            since_instant: Some("2026-01-01T00:00:00Z".to_owned()),
            to_rev: None,
            to_sha: None,
            ..range(None)
        };
        assert_eq!(window_flags(&since), " --since 2026-01-01T00:00:00Z");
    }

    #[test]
    fn messages_are_bounded_to_one_line() {
        let long = "x".repeat(1000);
        let bounded = bounded(&long);
        assert_eq!(bounded.chars().count(), MESSAGE_MAX_CHARS);
        assert!(bounded.ends_with('…'));
        assert_eq!(super::bounded("ok"), "ok");
    }

    #[test]
    fn split_out_record_moves_only_that_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let graph = dir.path().join("g.jsonl");
        let node = |id: &str| {
            serde_json::to_string(&GraphRecord::node(
                id.to_owned(),
                crate::ir::NodeKind::Repository,
                None,
                None,
                Some(id.to_owned()),
                format!("Repository {id}"),
            ))
            .expect("serialize")
        };
        // "tip-other" contains "tip" as a substring but is another record.
        let lines = [node("a"), node("tip"), node("tip-other"), node("b")];
        std::fs::write(&graph, lines.join("\n") + "\n").expect("write");
        let out = dir.path().join("tip.jsonl");
        assert_eq!(split_out_record(&graph, "tip", &out).expect("split"), 1);
        let kept = std::fs::read_to_string(&graph).expect("read");
        let tip = std::fs::read_to_string(&out).expect("read");
        assert_eq!(tip, format!("{}\n", lines[1]));
        assert_eq!(kept, format!("{}\n{}\n{}\n", lines[0], lines[2], lines[3]));
    }

    #[test]
    fn a_missing_frontier_has_no_tip() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(frontier_tip_sha(&dir.path().join("none.jsonl"), "repo").is_none());
        std::fs::write(dir.path().join("bad.jsonl"), "not json\n").expect("write");
        assert!(frontier_tip_sha(&dir.path().join("bad.jsonl"), "repo").is_none());
    }
}
