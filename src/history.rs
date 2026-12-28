//! Git history replay for bi-temporal code graph records.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    process::Stdio,
};

use crate::{
    PROCESS_STARTED_AT, code_graph_producer,
    crate_attribution::{CrateAttributionIndex, ManifestPackageFact, ManifestParseOutcome},
    error::{CodegraphError, Result},
    fs::SourceFile,
    identity,
    ir::{
        EdgeLabel, Graph, GraphRecord, HistoryReplayTipPayload, NodeKind, Producer, ProducerKind,
        SnapshotHead, SourceSnapshotPayload, TemporalMetadata, stable_id,
    },
    repository_record_from_identity, scan_source_text_records,
    shared_value::Shared,
    validate_repository,
};

/// Scans every Git commit reachable from `HEAD` into deterministic temporal
/// graph records.
///
/// The replay reads blobs through Git object commands and does not mutate the
/// caller's working tree.
///
/// # Errors
///
/// Returns an error when the repository path is invalid, Git is unavailable, or
/// a reachable source blob cannot be read. Blobs that cannot be decoded
/// or parsed at all are skipped with a diagnostic, never an abort.
pub fn scan_repository_history(repo_path: impl AsRef<Path>) -> Result<Graph> {
    scan_repository_history_with_override(repo_path, None)
}

/// Scans Git history with an optional identity override.
///
/// See `scan_repository_history` for full documentation.
///
/// # Errors
///
/// Returns an error when the repository path is invalid, Git is unavailable, or
/// a reachable source blob cannot be read. Blobs that cannot be decoded
/// or parsed at all are skipped with a diagnostic, never an abort.
pub fn scan_repository_history_with_override(
    repo_path: impl AsRef<Path>,
    repo_id_override: Option<&str>,
) -> Result<Graph> {
    scan_repository_history_inner(repo_path, repo_id_override, &HistoryWindow::Full)
}

/// Scans Git history with an optional identity override and a commit window
/// (issue #256).
///
/// `HistoryWindow::Full` replays the entire history exactly as
/// [`scan_repository_history`]; the three window forms bound the replay to the
/// selected commits and record the resolved window on a `HistoryReplayWindow`
/// graph node so a windowed store is never mistaken for full history.
///
/// # Errors
///
/// Returns an error when the repository path is invalid, Git is unavailable, a
/// reachable source blob cannot be read, a range revision does not
/// resolve, or the window selects no commits. Blobs that cannot be decoded
/// or parsed at all are skipped with a diagnostic, never an abort.
pub fn scan_repository_history_with_window(
    repo_path: impl AsRef<Path>,
    repo_id_override: Option<&str>,
    window: &HistoryWindow,
) -> Result<Graph> {
    scan_repository_history_inner(repo_path, repo_id_override, window)
}

/// What a streamed history replay wrote (issue #519).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamedHistoryStats {
    /// JSONL lines written to the output.
    pub records: usize,
    /// Commits replayed.
    pub commits: usize,
    /// Sorted runs the external sort spilled to disk (0 when the whole
    /// output fit in one in-memory run).
    pub spilled_runs: usize,
}

/// Replays Git history straight to canonical JSONL at `out` with bounded
/// memory (issue #519).
///
/// Writes the per-commit DELTA encoding of the replay (see
/// [`crate::history_delta`]): a commit carries only the records that differ
/// from the commit replayed before it, and its `Commit` node lists the IDs
/// that disappeared. [`crate::history_delta::materialize`] over the output
/// gives the same records as [`scan_repository_history_with_window`]
/// followed by [`redact_code_graph`](crate::redaction::redact_code_graph)
/// (pinned by test). It never holds more than one commit's records plus one
/// sort run in memory:
///
/// 1. each commit is replayed into its own graph, redacted, delta-encoded
///    against the previous commit, and appended to an unstamped spill file
///    (the producer envelope names every language seen across the whole
///    replay, so it is not known until the last commit);
/// 2. the spill is re-read line by line, producer-stamped, re-serialized, and
///    fed to an [`ExternalLineSorter`](crate::jsonl_sort::ExternalLineSorter)
///    that spills sorted runs of at most `run_budget_bytes`;
/// 3. the runs are k-way merged into `out`, replacing it atomically.
///
/// Peak disk use is about twice the output size, in a temporary directory
/// beside `out` that is removed on return. The trade is deliberate: an extra
/// serialize/parse pass buys memory that no longer grows with
/// commits × tree size.
///
/// # Errors
///
/// Returns the replay errors of [`scan_repository_history_with_window`] plus
/// IO errors from the spill or output files.
pub fn write_repository_history_jsonl(
    repo_path: impl AsRef<Path>,
    repo_id_override: Option<&str>,
    window: &HistoryWindow,
    walk: HistoryWalk,
    raw_literals: bool,
    out: &Path,
    run_budget_bytes: usize,
) -> Result<StreamedHistoryStats> {
    write_repository_history_jsonl_with_mode(
        repo_path,
        repo_id_override,
        window,
        walk,
        raw_literals,
        out,
        run_budget_bytes,
        ReplayMode::UnitCached,
    )
}

/// [`write_repository_history_jsonl`] with an explicit [`ReplayMode`]. Both
/// modes write identical bytes; [`ReplayMode::Full`] exists as the reference
/// the unit-cached replay is tested against.
///
/// # Errors
///
/// As [`write_repository_history_jsonl`].
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub fn write_repository_history_jsonl_with_mode(
    repo_path: impl AsRef<Path>,
    repo_id_override: Option<&str>,
    window: &HistoryWindow,
    walk: HistoryWalk,
    raw_literals: bool,
    out: &Path,
    run_budget_bytes: usize,
    mode: ReplayMode,
) -> Result<StreamedHistoryStats> {
    use crate::redaction::redact_code_graph_memoized;
    use std::io::{BufRead, BufReader, BufWriter, Write};

    let repo_root = repo_path.as_ref();
    let spill_parent = out
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let spill_dir = tempfile::Builder::new()
        .prefix(".egregore-history-")
        .tempdir_in(spill_parent)
        .map_err(|source| CodegraphError::WriteFile {
            path: spill_parent.to_path_buf(),
            source,
        })?;
    let spill_path = spill_dir.path().join("unstamped.jsonl");
    let write_err = |source| CodegraphError::WriteFile {
        path: spill_path.clone(),
        source,
    };
    let mut spill = BufWriter::new(std::fs::File::create(&spill_path).map_err(write_err)?);

    let repository_id = repository_record_from_identity(&identity::compute_repository_identity(
        repo_root,
        repo_id_override,
    ))
    .0;
    let mut language_tags = BTreeSet::new();
    let mut commits = 0usize;
    // Per-commit delta encoding: a commit writes only the records that
    // differ from the commit replayed before it (see `history_delta`).
    let mut encoder = crate::history_delta::DeltaEncoder::new();
    // Records that cannot be redacted inside their own commit batch: the
    // non-commit Repository batches, plus any record whose temporal metadata
    // is not its batch's commit. Redaction groups by temporal metadata, so a
    // group must be redacted in one call to mint exactly the per-group
    // diagnostic the whole-graph pass would. These are a handful of records.
    let mut residual = Graph::new();
    // Unchanged files re-emit identical texts every commit (`ReplayMemo`).
    let mut memo = crate::redaction::RedactionMemo::default();
    let spill_records = |records: Vec<GraphRecord>, spill: &mut BufWriter<std::fs::File>| {
        for mut record in records {
            // Pass 2 stamps the replay-wide producer onto every line, which
            // replaces any producer a record carries here; drop it now so
            // each spilled line is the unstamped form
            // `append_producer_json` expects.
            clear_producer(&mut record);
            let line = serde_json::to_string(&record)?;
            spill
                .write_all(line.as_bytes())
                .and_then(|()| spill.write_all(b"\n"))
                .map_err(write_err)?;
        }
        Ok::<(), CodegraphError>(())
    };

    let transaction_time = replay_history_batches_with(
        repo_root,
        repo_id_override,
        window,
        walk,
        (mode == ReplayMode::UnitCached).then_some(raw_literals),
        &mut |batch| match batch {
            ReplayBatch::Encoded(batch_commit) => {
                commits += 1;
                language_tags.extend(batch_commit.language_tags);
                residual.append(Graph::from_records(batch_commit.foreign));
                spill_records(batch_commit.own, &mut spill)
            }
            ReplayBatch::Repository(graph) => {
                crate::collect_language_tags(graph.records(), &mut language_tags);
                residual.append(graph);
                Ok(())
            }
            ReplayBatch::Commit { temporal, graph } => {
                commits += 1;
                crate::collect_language_tags(graph.records(), &mut language_tags);
                // Split off the (few) foreign records in place: rebuilding
                // both halves would copy every multi-kilobyte record.
                let mut own = graph.into_records();
                let foreign: Vec<GraphRecord> = own
                    .extract_if(.., |record| record_temporal(record) != Some(&temporal))
                    .collect();
                residual.append(Graph::from_records(foreign));
                redact_code_graph_memoized(&mut own, raw_literals, &repository_id, &mut memo);
                // Encode after redaction: the delta compares the records
                // exactly as they are written.
                let own = encoder.encode_commit(&temporal.git_commit, own);
                spill_records(own, &mut spill)
            }
        },
    )?;
    let mut residual = residual.into_records();
    crate::redaction::redact_code_graph(&mut residual, raw_literals, &repository_id);
    spill_records(residual, &mut spill)?;
    spill.flush().map_err(write_err)?;
    drop(spill);

    let producer = history_producer(
        &crate::languages_from_tags(&language_tags),
        &transaction_time,
    );
    let mut sorter =
        crate::jsonl_sort::ExternalLineSorter::new_in(spill_dir.path(), run_budget_bytes)?;
    let reader = BufReader::new(std::fs::File::open(&spill_path).map_err(|source| {
        CodegraphError::ReadFile {
            path: spill_path.clone(),
            source,
        }
    })?);
    // Stamping splices the serialized producer in; no parse per line.
    let producer_json = serde_json::to_string(&producer)?;
    for line in reader.lines() {
        let line = line.map_err(|source| CodegraphError::ReadFile {
            path: spill_path.clone(),
            source,
        })?;
        sorter.push(stamp_spilled_line(&line, &producer_json, &producer)?)?;
    }
    let records = sorter.len();
    let spilled_runs = sorter.spilled_runs();
    sorter.finish(out)?;
    Ok(StreamedHistoryStats {
        records,
        commits,
        spilled_runs,
    })
}

/// Removes the producer envelope from a record.
/// What [`write_resumed_history_jsonl`] did (issue #651).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamedResume {
    /// The resume ran. `processed` counts the new commits replayed (with
    /// none, `out` is not written), `skipped` the commits the frontier
    /// covered.
    Resumed {
        /// New commits replayed in this run.
        processed: usize,
        /// Commits the frontier already covered.
        skipped: usize,
    },
    /// The frontier needs the in-memory resume
    /// ([`scan_repository_history_resumed`]); nothing was written.
    InMemory(InMemoryResumeReason),
}

/// Why a frontier needs the in-memory resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InMemoryResumeReason {
    /// The frontier holds several repositories. Which records are the
    /// resumed repository's own takes every edge.
    SeveralRepositories,
    /// A delta chain shares a commit SHA with an unmarked commit, so its
    /// routing takes every edge.
    SharedCommitShas,
    /// A frontier record carries a secret that this resume redacts (the
    /// frontier was written with `--raw-literals`). The redaction evidence
    /// is per commit group, which a stream of sorted lines does not hold.
    UnredactedRecords,
}

/// A record of a resume frontier that the resume re-derives.
fn is_frontier_stamp(record: &GraphRecord, repository_id: &str, tip_id: &str) -> bool {
    is_resume_stamp(record, repository_id, tip_id)
}

/// Reads each record of the graph JSONL at `path` in file order, with its
/// index among the non-empty lines.
fn for_each_frontier_record(
    path: &Path,
    mut each: impl FnMut(usize, GraphRecord) -> Result<()>,
) -> Result<()> {
    use std::io::BufRead as _;
    let invalid = |message: String| CodegraphError::HistoryResume {
        code: "invalid_frontier",
        message,
    };
    let file = std::fs::File::open(path).map_err(|error| {
        invalid(format!(
            "cannot read resume frontier {}: {error}",
            path.display()
        ))
    })?;
    let mut index = 0usize;
    for (number, line) in std::io::BufReader::new(file).lines().enumerate() {
        let line = line.map_err(|error| {
            invalid(format!(
                "cannot read resume frontier {}: {error}",
                path.display()
            ))
        })?;
        if line.trim().is_empty() {
            continue;
        }
        let record =
            crate::adapters::record_from_jsonl_line(&line, number + 1).map_err(|error| {
                invalid(format!(
                    "cannot parse resume frontier {} as JSONL: {error}",
                    path.display()
                ))
            })?;
        each(index, record)?;
        index += 1;
    }
    Ok(())
}

/// Whether redacting `record` with `raw_literals` off would change it.
fn would_redact(record: &GraphRecord) -> bool {
    let GraphRecord::Node {
        kind,
        summary,
        signature,
        doc,
        ..
    } = record
    else {
        return false;
    };
    if !crate::redaction::is_code_graph_kind(*kind) {
        return false;
    }
    let (mut summary, mut signature, mut doc) = (summary.clone(), signature.clone(), doc.clone());
    !crate::redaction::redact_node_text_fields(
        &mut summary,
        &mut signature,
        &mut doc,
        crate::redaction::REDACTION_MARKER,
    )
    .is_empty()
}

/// What the first read of a frontier found.
#[derive(Default)]
struct FrontierScan {
    planner: crate::history_delta::HistoryReadPlanner,
    repositories: BTreeSet<String>,
    tip: Option<HistoryReplayTipPayload>,
    tip_attached: bool,
    tip_repositories: BTreeSet<String>,
    windows: Vec<crate::ir::HistoryReplayWindowPayload>,
    /// A window belongs to another repository identity than this resume.
    foreign_window: bool,
    language_tags: BTreeSet<&'static str>,
    needs_redaction: bool,
}

/// Where a resumed frontier ends.
enum FrontierEnd {
    /// At the tip of a full replay.
    Tip(HistoryReplayTipPayload),
    /// At the newest commit of a first-parent count window.
    Window(crate::ir::HistoryReplayWindowPayload),
}

impl FrontierEnd {
    /// The newest commit that the frontier covers.
    fn sha(&self) -> &str {
        match self {
            Self::Tip(tip) => &tip.tip_sha,
            Self::Window(window) => &window.newest_commit_sha,
        }
    }

    /// How many commits the frontier covers.
    const fn covered(&self) -> usize {
        match self {
            Self::Tip(tip) => tip.covered_commit_count,
            Self::Window(window) => window.selected_commit_count,
        }
    }

    /// The walk that made the frontier.
    const fn walk(&self) -> HistoryWalk {
        HistoryWalk::from_first_parent(match self {
            Self::Tip(tip) => tip.first_parent,
            Self::Window(window) => window.first_parent,
        })
    }

    /// The ID of the node that says where the frontier ends. A resume
    /// writes that node and its edge anew.
    fn node_id(&self, repository_id: &str) -> String {
        match self {
            Self::Tip(_) => history_replay_tip_id(repository_id),
            Self::Window(window) => history_replay_window_id(repository_id, window),
        }
    }

    /// The node and edge of this end after a resume that added `new`
    /// commits up to `head`.
    fn moved_to(
        self,
        head: &GitCommit,
        new: usize,
        repository_id: &str,
        transaction_time: &str,
    ) -> (GraphRecord, GraphRecord) {
        let covered = self.covered() + new;
        match self {
            Self::Tip(tip) => history_replay_tip_records(
                repository_id,
                head,
                covered,
                HistoryWalk::from_first_parent(tip.first_parent),
                transaction_time,
            ),
            // The window keeps its oldest commit and grows, so it is the
            // window that a fresh replay of `covered` commits records.
            Self::Window(mut window) => {
                window.selected_commit_count = covered;
                window.max_commits = Some(covered);
                window.newest_commit_sha.clone_from(&head.sha);
                history_replay_window_records(repository_id, window, transaction_time)
            }
        }
    }
}

/// The one window of `windows` that a resume can go on from: a count window
/// of the first-parent chain. A topo window is not one, because a longer
/// topo window can select other old commits. Several windows are not one
/// chain.
fn extendable_window(
    mut windows: Vec<crate::ir::HistoryReplayWindowPayload>,
) -> Option<crate::ir::HistoryReplayWindowPayload> {
    let window = windows.pop()?;
    (windows.is_empty() && window.window == "count" && window.first_parent).then_some(window)
}

/// Resumes a replay from the frontier at `frontier` straight to canonical
/// JSONL at `out`, reading the frontier as a stream (issue #651).
///
/// It writes the bytes that [`scan_repository_history_resumed`] followed by
/// the CLI's redaction and delta encoding writes, which are the bytes of a
/// fresh full replay (pinned by test), but it never holds the frontier: it
/// keeps a few fields per frontier record for the delta chain, the
/// fingerprints of the tip state, and one new commit's records at a time.
///
/// 1. A first read of the frontier finds the tip, the chain stubs, the
///    languages, and whether any record needs redaction.
/// 2. A second read fingerprints the records of the tip state, which the
///    first new commit's delta is encoded against.
/// 3. Each new commit is replayed, redacted, delta-encoded and spilled.
/// 4. A third read stamps each prior record with the new producer, and an
///    external sort merges it with the spill into `out`, replacing it
///    atomically. `out` may name the frontier.
///
/// A frontier that the stream cannot resume exactly answers
/// [`StreamedResume::InMemory`] and writes nothing.
///
/// # Errors
///
/// [`CodegraphError::HistoryResume`] with the code of the in-memory resume:
/// `invalid_frontier`, `repository_identity_mismatch`, `no_resume_point`,
/// `history_walk_mismatch` (the frontier's walk is not `walk`) or
/// `history_rewrite_detected`. Git, replay and IO errors as a full replay.
#[allow(clippy::too_many_lines)]
pub fn write_resumed_history_jsonl(
    repo_path: impl AsRef<Path>,
    repo_id_override: Option<&str>,
    frontier: &Path,
    walk: HistoryWalk,
    raw_literals: bool,
    out: &Path,
    run_budget_bytes: usize,
) -> Result<StreamedResume> {
    write_resumed_jsonl(
        repo_path.as_ref(),
        repo_id_override,
        frontier,
        (walk, false),
        raw_literals,
        out,
        run_budget_bytes,
    )
}

/// [`write_resumed_history_jsonl`] of the first-parent chain that also goes
/// on from a `--max-commits` window.
///
/// A window that slides starts at another commit each time, and its first
/// commit is a full copy of the tree. So a store that is fed one window
/// after the other takes a new full copy per run. This resume keeps the
/// oldest commit of the window and adds only the new commits: a frontier of
/// the newest `n` commits and `k` new ones give the bytes of a fresh
/// `--max-commits n+k` replay.
///
/// # Errors
///
/// As [`write_resumed_history_jsonl`].
pub fn write_extended_window_jsonl(
    repo_path: impl AsRef<Path>,
    repo_id_override: Option<&str>,
    frontier: &Path,
    raw_literals: bool,
    out: &Path,
    run_budget_bytes: usize,
) -> Result<StreamedResume> {
    write_resumed_jsonl(
        repo_path.as_ref(),
        repo_id_override,
        frontier,
        (HistoryWalk::FirstParent, true),
        raw_literals,
        out,
        run_budget_bytes,
    )
}

/// The streamed resume. With `extend_window`, a frontier without a tip may
/// end at a window instead.
#[allow(clippy::too_many_lines)]
fn write_resumed_jsonl(
    repo_root: &Path,
    repo_id_override: Option<&str>,
    frontier: &Path,
    (walk, extend_window): (HistoryWalk, bool),
    raw_literals: bool,
    out: &Path,
    run_budget_bytes: usize,
) -> Result<StreamedResume> {
    use crate::redaction::redact_code_graph_memoized;
    use std::io::{BufRead as _, BufReader, BufWriter, Write as _};

    std::sync::LazyLock::force(&PROCESS_STARTED_AT);
    validate_repository(repo_root)?;
    let repo_identity = identity::compute_repository_identity(repo_root, repo_id_override);
    let (repository_id, repository) = repository_record_from_identity(&repo_identity);
    let tip_id = history_replay_tip_id(&repository_id);

    // 1. The tip, the chain stubs and what else the resume needs.
    let mut scan = FrontierScan::default();
    for_each_frontier_record(frontier, |_, record| {
        scan.planner.push(&record);
        if let GraphRecord::Node {
            kind: NodeKind::Repository,
            ..
        } = &record
        {
            scan.repositories.insert(record.id().to_owned());
        }
        if let Some(tip) = record.history_replay_tip() {
            scan.tip_repositories.insert(tip.repository_id.clone());
            if record.id() == tip_id {
                scan.tip = Some(tip.clone());
            }
        }
        if let Some(window) = record.history_replay_window() {
            // The ID of a window folds in its repository.
            scan.foreign_window |= record.id() != history_replay_window_id(&repository_id, window);
            scan.windows.push(window.clone());
        }
        if let GraphRecord::Edge {
            label: EdgeLabel::Contains,
            source,
            target,
            ..
        } = &record
            && *source == repository_id
            && *target == tip_id
        {
            scan.tip_attached = true;
        }
        if !is_frontier_stamp(&record, &repository_id, &tip_id) {
            crate::collect_language_tags(std::slice::from_ref(&record), &mut scan.language_tags);
            if !raw_literals && !scan.needs_redaction && would_redact(&record) {
                scan.needs_redaction = true;
            }
        }
        Ok(())
    })?;
    let end = match scan.tip.filter(|_| scan.tip_attached) {
        Some(tip) => Some(FrontierEnd::Tip(tip)),
        None if extend_window && scan.foreign_window => {
            return Err(CodegraphError::HistoryResume {
                code: "repository_identity_mismatch",
                message: format!(
                    "the window of resume frontier {} belongs to another repository than {repository_id}; resume points never cross repository identities",
                    frontier.display(),
                ),
            });
        }
        None if extend_window => extendable_window(scan.windows).map(FrontierEnd::Window),
        None => None,
    };
    let Some(end) = end else {
        let display = frontier.display();
        if !scan.tip_repositories.is_empty() && !scan.tip_repositories.contains(&repository_id) {
            return Err(CodegraphError::HistoryResume {
                code: "repository_identity_mismatch",
                message: format!(
                    "resume frontier {display} belongs to repository {}; current repository is {repository_id}; resume points never cross repository identities",
                    scan.tip_repositories
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
            });
        }
        return Err(CodegraphError::HistoryResume {
            code: "no_resume_point",
            message: format!(
                "resume frontier {display} has no history-replay tip for this repository; resume from a full scan-history output",
            ),
        });
    };
    let frontier_walk = end.walk();
    if frontier_walk != walk {
        return Err(walk_mismatch(frontier, frontier_walk, walk));
    }
    if scan.repositories.len() > 1 {
        return Ok(StreamedResume::InMemory(
            InMemoryResumeReason::SeveralRepositories,
        ));
    }
    if scan.needs_redaction {
        return Ok(StreamedResume::InMemory(
            InMemoryResumeReason::UnredactedRecords,
        ));
    }
    if !tip_is_ancestor_of_head(repo_root, end.sha())? {
        let short = end.sha().chars().take(8).collect::<String>();
        return Err(CodegraphError::HistoryResume {
            code: "history_rewrite_detected",
            message: format!(
                "stored history tip {short} is not an ancestor of HEAD; the repository history was rewritten (force-push or rebase). Recovery: run a full scan-history without --resume-from",
            ),
        });
    }
    let mut replayed_shas = trunk_of(repo_root, walk, end.sha())?;
    if let (FrontierEnd::Window(window), Some(replayed)) = (&end, &mut replayed_shas) {
        // The window never replayed the commits before its oldest one.
        let range = format!("{}..HEAD", window.oldest_commit_sha);
        let output = git_output(repo_root, &["rev-list", "--first-parent", &range])?;
        *replayed = output.lines().map(|line| line.trim().to_owned()).collect();
        replayed.insert(window.oldest_commit_sha.clone());
    }
    let new_commits = list_new_commits(repo_root, end.sha(), walk)?;
    if new_commits.is_empty() {
        // The frontier already holds the converged record set: `out` is
        // left untouched, as by the in-memory resume.
        return Ok(StreamedResume::Resumed {
            processed: 0,
            skipped: end.covered(),
        });
    }

    // 2. The state the first new commit is encoded against.
    let mut encoder = match scan.planner.resume_state(&repository_id, end.sha()) {
        crate::history_delta::ResumeStatePlan::NoChain => crate::history_delta::DeltaEncoder::new(),
        crate::history_delta::ResumeStatePlan::NeedsOwners => {
            return Ok(StreamedResume::InMemory(
                InMemoryResumeReason::SharedCommitShas,
            ));
        }
        crate::history_delta::ResumeStatePlan::State(mut state) => {
            for_each_frontier_record(frontier, |index, record| {
                if state.wants(index) {
                    state.push(index, &record);
                }
                Ok(())
            })?;
            crate::history_delta::DeltaEncoder::resume(end.sha().to_owned(), state.finish())
        }
    };

    // 3. The new commits, one at a time, to an unstamped spill.
    let spill_parent = out
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let spill_dir = tempfile::Builder::new()
        .prefix(".egregore-resume-")
        .tempdir_in(spill_parent)
        .map_err(|source| CodegraphError::WriteFile {
            path: spill_parent.to_path_buf(),
            source,
        })?;
    let spill_path = spill_dir.path().join("unstamped.jsonl");
    let write_err = |source| CodegraphError::WriteFile {
        path: spill_path.clone(),
        source,
    };
    let mut spill = BufWriter::new(std::fs::File::create(&spill_path).map_err(write_err)?);
    let mut spill_records = |records: Vec<GraphRecord>| -> Result<()> {
        for mut record in records {
            clear_producer(&mut record);
            let line = serde_json::to_string(&record)?;
            spill
                .write_all(line.as_bytes())
                .and_then(|()| spill.write_all(b"\n"))
                .map_err(write_err)?;
        }
        Ok(())
    };
    let stamp = repository_stamp(repo_root, &repository_id, repository)?;
    let transaction_time = stamp.transaction_time.clone();
    let mut language_tags = scan.language_tags;
    // Records that are not their commit's own (the Repository stamp, the
    // tip, any record stamped otherwise): redacted together at the end, as
    // the streamed full replay does.
    let mut residual = vec![stamp.node];
    let mut replay_memo = ReplayMemo::default();
    let mut redaction_memo = crate::redaction::RedactionMemo::default();
    for commit in &new_commits {
        let mut commit_graph = Graph::new();
        replay_commit(
            repo_root,
            &repository_id,
            commit,
            replayed_shas.as_ref(),
            &mut replay_memo,
            &mut commit_graph,
        )?;
        crate::collect_language_tags(commit_graph.records(), &mut language_tags);
        let temporal = commit.temporal();
        let mut own = commit_graph.into_records();
        residual.extend(own.extract_if(.., |record| record_temporal(record) != Some(&temporal)));
        redact_code_graph_memoized(&mut own, raw_literals, &repository_id, &mut redaction_memo);
        spill_records(encoder.encode_commit(&commit.sha, own))?;
    }
    let new_head = match stamp.head_sha {
        Some(sha) => commit_metadata(repo_root, &sha)?,
        None => commit_metadata(repo_root, end.sha())?,
    };
    let skipped = end.covered();
    let end_id = end.node_id(&repository_id);
    let (end_node, end_edge) = end.moved_to(
        &new_head,
        new_commits.len(),
        &repository_id,
        &transaction_time,
    );
    residual.push(end_node);
    residual.push(end_edge);
    crate::collect_language_tags(&residual, &mut language_tags);
    crate::redaction::redact_code_graph(&mut residual, raw_literals, &repository_id);
    spill_records(residual)?;
    spill.flush().map_err(write_err)?;
    drop(spill);

    // 4. Every prior record with the new producer, merged with the spill.
    let producer = history_producer(
        &crate::languages_from_tags(&language_tags),
        &transaction_time,
    );
    let producer_json = serde_json::to_string(&producer)?;
    let mut sorter =
        crate::jsonl_sort::ExternalLineSorter::new_in(spill_dir.path(), run_budget_bytes)?;
    for_each_frontier_record(frontier, |_, mut record| {
        if is_frontier_stamp(&record, &repository_id, &end_id) {
            return Ok(());
        }
        clear_producer(&mut record);
        let line = serde_json::to_string(&record)?;
        sorter.push(stamp_spilled_line(&line, &producer_json, &producer)?)
    })?;
    let reader = BufReader::new(std::fs::File::open(&spill_path).map_err(|source| {
        CodegraphError::ReadFile {
            path: spill_path.clone(),
            source,
        }
    })?);
    for line in reader.lines() {
        let line = line.map_err(|source| CodegraphError::ReadFile {
            path: spill_path.clone(),
            source,
        })?;
        sorter.push(stamp_spilled_line(&line, &producer_json, &producer)?)?;
    }
    sorter.finish(out)?;
    Ok(StreamedResume::Resumed {
        processed: new_commits.len(),
        skipped,
    })
}

/// The refusal of a resume whose frontier was walked as `frontier` and
/// whose run asks for `wanted`.
pub(crate) fn walk_mismatch(
    path: &Path,
    frontier: HistoryWalk,
    wanted: HistoryWalk,
) -> CodegraphError {
    let name = |walk: HistoryWalk| {
        if walk.is_first_parent() {
            "a first-parent"
        } else {
            "a topo-order"
        }
    };
    CodegraphError::HistoryResume {
        code: "history_walk_mismatch",
        message: format!(
            "resume frontier {} is {} replay, but this run asks for {} replay; give --first-parent exactly when the frontier was made with it, or replay the full history",
            path.display(),
            name(frontier),
            name(wanted),
        ),
    }
}

fn clear_producer(record: &mut GraphRecord) {
    match record {
        GraphRecord::Node { producer, .. }
        | GraphRecord::Edge { producer, .. }
        | GraphRecord::Tombstone { producer, .. } => *producer = None,
    }
}

/// Stamps the replay producer onto one unstamped spill line.
///
/// Uses the [`append_producer_json`] splice, falling back to a parse and
/// re-serialize only for a line that is not a JSON object (never produced by
/// the spill, kept so a malformed line still surfaces as a parse error).
fn stamp_spilled_line(line: &str, producer_json: &str, producer: &Producer) -> Result<String> {
    if let Some(stamped) = append_producer_json(line, producer_json) {
        return Ok(stamped);
    }
    let record: GraphRecord = serde_json::from_str(line)?;
    Ok(serde_json::to_string(
        &record.with_producer(producer.clone()),
    )?)
}

/// Stamps a serialized producer onto the JSON of a record that has none.
///
/// `producer` is the last field of every [`GraphRecord`] variant and is
/// skipped when `None`, so serializing `record.with_producer(p)` yields the
/// unstamped object with `,"producer":<p>` inserted before its closing brace.
/// `line` must be `serde_json::to_string` of a producer-less record and
/// `producer_json` that of the producer; the result is then byte-identical to
/// serializing the stamped record. Returns `None` when `line` is not a
/// non-empty JSON object, so the caller can fall back to a full round trip.
fn append_producer_json(line: &str, producer_json: &str) -> Option<String> {
    let body = line.strip_suffix('}')?;
    if !body.starts_with('{') || body.len() < 2 {
        return None;
    }
    let mut stamped = String::with_capacity(line.len() + producer_json.len() + 13);
    stamped.push_str(body);
    stamped.push_str(",\"producer\":");
    stamped.push_str(producer_json);
    stamped.push('}');
    Some(stamped)
}

/// The temporal metadata a record carries, if any.
fn record_temporal(record: &GraphRecord) -> Option<&TemporalMetadata> {
    match record {
        GraphRecord::Node { temporal, .. } | GraphRecord::Edge { temporal, .. } => {
            temporal.as_deref()
        }
        GraphRecord::Tombstone { .. } => None,
    }
}

/// Commit-window selector for history replay (issue #256).
///
/// The window bounds which commits are replayed; the temporal selectors
/// (`since`/`as_of`, issues #66/#118) instead filter *queries* over an
/// already-ingested store. `Full` is the historical default: every commit
/// reachable from `HEAD`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HistoryWindow {
    /// Replay the entire history reachable from `HEAD` (default; unchanged).
    #[default]
    Full,
    /// Replay the `max_commits` most-recent commits reachable from `HEAD`.
    /// The walk never visits more than `max_commits` commits.
    Count {
        /// Maximum commits to replay; always ≥ 1 (zero is rejected).
        max_commits: usize,
    },
    /// Replay commits whose committer time is at or after the instant.
    Since {
        /// The `--since` instant, normalized to UTC `Z` RFC 3339 form.
        instant: String,
    },
    /// Replay commits in the `<from>..<to>` revision range (`from`
    /// exclusive, `to` inclusive). A missing `to` defaults to `HEAD`; a
    /// missing `from` replays everything reachable from `to`.
    Range {
        /// Range start revision, as given on the command line.
        from: Option<String>,
        /// Range end revision, as given on the command line.
        to: Option<String>,
    },
}

impl HistoryWindow {
    /// Builds the window from raw `scan-history` flag values (issue #256).
    ///
    /// At most one window form may be given: `--max-commits`, `--since`, and
    /// the `--from`/`--to` pair conflict pairwise. `--max-commits` must parse
    /// as a positive integer and `--since` as an RFC 3339 instant (normalized
    /// to UTC `Z` form). Every violation returns
    /// [`CodegraphError::HistoryWindow`] with a machine-readable `code`
    /// (`conflicting_window` or `invalid_window`).
    ///
    /// # Errors
    ///
    /// Returns `HistoryWindow` when the flags conflict or a window value does
    /// not parse.
    pub fn from_flags(
        max_commits: Option<&str>,
        since: Option<&str>,
        from: Option<String>,
        to: Option<String>,
    ) -> Result<Self> {
        let forms = usize::from(max_commits.is_some())
            + usize::from(since.is_some())
            + usize::from(from.is_some() || to.is_some());
        if forms > 1 {
            return Err(CodegraphError::HistoryWindow {
                code: "conflicting_window",
                message: "only one of --max-commits, --since, or --from/--to may be given"
                    .to_owned(),
            });
        }
        if let Some(raw) = max_commits {
            let max_commits = raw
                .parse::<usize>()
                .map_err(|_| CodegraphError::HistoryWindow {
                    code: "invalid_window",
                    message: format!("--max-commits must be a positive integer, got {raw:?}"),
                })?;
            if max_commits == 0 {
                return Err(CodegraphError::HistoryWindow {
                    code: "invalid_window",
                    message: "--max-commits must be at least 1".to_owned(),
                });
            }
            return Ok(Self::Count { max_commits });
        }
        if let Some(raw) = since {
            return Ok(Self::Since {
                instant: normalize_since_instant(raw)?,
            });
        }
        if from.is_some() || to.is_some() {
            return Ok(Self::Range { from, to });
        }
        Ok(Self::Full)
    }
}

/// Which commits reachable from `HEAD` a history replay walks (issue #651).
///
/// A replay delta-encodes each commit against the commit it replayed just
/// before. In topo order that commit is often not a parent: on a history
/// whose branches fork from an old trunk and merge late, the replay jumps
/// between unrelated trees, and a small merge re-emits most of the tree.
/// The first-parent walk replays only the trunk, so the commit before is
/// always the first parent, and a merge records only what it brought in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HistoryWalk {
    /// Every commit reachable from `HEAD`, in topo order (the default).
    #[default]
    Topo,
    /// The first-parent chain of `HEAD` only (`scan-history --first-parent`).
    /// A merge's changes are its diff against its first parent, and its
    /// other parents, which are not replayed, get no `PARENT_OF` edge.
    FirstParent,
}

impl HistoryWalk {
    /// The walk that `first_parent` names.
    #[must_use]
    pub const fn from_first_parent(first_parent: bool) -> Self {
        if first_parent {
            Self::FirstParent
        } else {
            Self::Topo
        }
    }

    /// Whether this is the first-parent walk.
    #[must_use]
    pub const fn is_first_parent(self) -> bool {
        matches!(self, Self::FirstParent)
    }

    /// The `rev-list` flag of this walk, if it has one.
    const fn rev_list_flag(self) -> Option<&'static str> {
        match self {
            Self::Topo => None,
            Self::FirstParent => Some("--first-parent"),
        }
    }

    /// Marks each of `commits` as walked this way.
    fn mark(self, commits: &mut [GitCommit]) {
        for commit in commits {
            commit.first_parent = self.is_first_parent();
        }
    }
}

/// Resolves `window` against the repository without replaying anything, so a
/// caller can refuse an unresolvable or empty window before doing other work
/// (issue #519: `eg init` checks its window before the tree stages write).
///
/// # Errors
///
/// Returns [`CodegraphError::HistoryWindow`] (`empty_window`,
/// `unresolved_revision`, …) exactly as a replay would.
#[cfg_attr(not(feature = "embedded-aletheiadb"), allow(dead_code))]
pub(crate) fn preflight_window(repo_root: &Path, window: &HistoryWindow) -> Result<()> {
    resolve_window(repo_root, window, HistoryWalk::Topo).map(|_| ())
}

/// Normalizes a `--since` flag value to UTC `Z` RFC 3339 form (issue #256).
///
/// Fractional seconds are preserved; the value must carry an explicit offset
/// (a bare date like `2026-01-04` is not RFC 3339 and is rejected).
///
/// # Errors
///
/// Returns `invalid_window` when the value is not a valid RFC 3339 instant.
fn normalize_since_instant(raw: &str) -> Result<String> {
    let parsed =
        chrono::DateTime::parse_from_rfc3339(raw).map_err(|_| CodegraphError::HistoryWindow {
            code: "invalid_window",
            message: format!("--since must be an RFC 3339 instant, got {raw:?}"),
        })?;
    Ok(parsed
        .to_utc()
        .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
}

/// A [`HistoryWindow`] resolved against a repository: the selected commits in
/// replay (oldest-first) order plus, for windowed replays, the summary facts
/// recorded on the `HistoryReplayWindow` node.
struct ResolvedWindow {
    /// The commits to replay, oldest first.
    commits: Vec<GitCommit>,
    /// Payload recorded on the `HistoryReplayWindow` node; `None` for the
    /// full-history default, which emits no window node (issue #256 AC1).
    payload: Option<crate::ir::HistoryReplayWindowPayload>,
}

/// Resolves a window to its commit list via read-only `git rev-list` plumbing
/// (issue #256).
///
/// `HistoryWindow::Full` runs the exact pre-#256 `rev-list` invocation, so an
/// unwindowed replay is byte-identical to today. Every other form pushes the
/// bound down into `rev-list` itself, so the walk cost scales with the window
/// rather than total history depth. The commands are read-only and run with
/// `GIT_OPTIONAL_LOCKS=0` like the rest of the replay, preserving issue #110's
/// no-mutation guarantee.
///
/// # Errors
///
/// Returns `unresolvable_rev` when a `--from`/`--to` revision does not resolve
/// to a commit, and `empty_window` when the resolved window selects no
/// commits.
#[allow(clippy::too_many_lines)]
fn resolve_window(
    repo_root: &Path,
    window: &HistoryWindow,
    walk: HistoryWalk,
) -> Result<ResolvedWindow> {
    let (kind, max_commits, since_instant, from_rev, to_rev, from_sha, to_sha, rev_args) =
        match window {
            HistoryWindow::Count { max_commits } => (
                "count",
                Some(*max_commits),
                None,
                None,
                None,
                None,
                None,
                vec![format!("-n{max_commits}")],
            ),
            HistoryWindow::Since { instant } => (
                "since",
                None,
                Some(instant.clone()),
                None,
                None,
                None,
                None,
                vec![format!("--since={instant}")],
            ),
            HistoryWindow::Range { from, to } => {
                let to_rev = to.clone().unwrap_or_else(|| "HEAD".to_owned());
                let to_sha = resolve_rev(repo_root, &to_rev, "--to")?;
                let (from_rev, from_sha, range) = match from {
                    Some(from_rev) => {
                        let from_sha = resolve_rev(repo_root, from_rev, "--from")?;
                        let range = format!("{from_sha}..{to_sha}");
                        (Some(from_rev.clone()), Some(from_sha), range)
                    }
                    None => (None, None, to_sha.clone()),
                };
                (
                    "range",
                    None,
                    None,
                    from_rev,
                    Some(to_rev),
                    from_sha,
                    Some(to_sha),
                    vec![range],
                )
            }
            HistoryWindow::Full => {
                // The full-history default runs the exact pre-#256 `rev-list`
                // invocation and records no window node, so an unwindowed
                // replay is byte-identical to today (issue #256 AC1).
                return Ok(ResolvedWindow {
                    commits: list_commits(repo_root, walk)?,
                    payload: None,
                });
            }
        };

    let mut full_args: Vec<&str> = vec!["rev-list", "--reverse", "--topo-order"];
    full_args.extend(walk.rev_list_flag());
    for bound in &rev_args {
        full_args.push(bound);
    }
    // A range carries its own revision operand (`<from>..<to>` or `<to>`);
    // every other form is bounded from `HEAD`, exactly like the full-history
    // path below.
    if !matches!(window, HistoryWindow::Range { .. }) {
        full_args.push("HEAD");
    }
    let output = git_output(repo_root, &full_args)?;
    let shas: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let mut commits = shas
        .iter()
        .map(|sha| commit_metadata(repo_root, sha))
        .collect::<Result<Vec<GitCommit>>>()?;
    if let HistoryWindow::Since { instant } = window {
        apply_since_backstop(&mut commits, instant);
    }
    walk.mark(&mut commits);
    if commits.is_empty() {
        return Err(CodegraphError::HistoryWindow {
            code: "empty_window",
            message: format!("the {kind} window selects no commits"),
        });
    }
    let oldest = commits
        .first()
        .map(|commit| commit.sha.clone())
        .unwrap_or_default();
    let newest = commits
        .last()
        .map(|commit| commit.sha.clone())
        .unwrap_or_default();
    let selected_commit_count = commits.len();
    Ok(ResolvedWindow {
        commits,
        payload: Some(crate::ir::HistoryReplayWindowPayload {
            window: kind.to_owned(),
            selected_commit_count,
            max_commits,
            since_instant,
            from_rev,
            to_rev,
            from_sha,
            to_sha,
            oldest_commit_sha: oldest,
            newest_commit_sha: newest,
            first_parent: walk.is_first_parent(),
        }),
    })
}

/// Re-checks a `--since` bound in Rust against each commit's committer date
/// (issue #256).
///
/// Git's `--since` misparses ISO-8601 instants with years >= 2100 (git 2.43
/// silently treats them as the epoch, selecting every commit), so the bound
/// is verified here. Without this a far-future `--since` would replay history
/// instead of failing as an empty window. The bound stays inclusive, matching
/// git's `--since` semantics for well-formed dates.
fn apply_since_backstop(commits: &mut Vec<GitCommit>, instant: &str) {
    if let Ok(since_utc) = chrono::DateTime::parse_from_rfc3339(instant).map(|dt| dt.to_utc()) {
        commits.retain(|commit| {
            chrono::DateTime::parse_from_rfc3339(&commit.committed_at)
                .map_or(true, |dt| dt.to_utc() >= since_utc)
        });
    }
}

/// Resolves a `--from`/`--to` revision to a commit SHA (issue #256).
///
/// `rev-parse --verify <rev>^{commit}` is read-only; an unresolvable revision
/// becomes an `unresolvable_rev` diagnostic naming the flag, never Git's raw
/// stderr.
///
/// # Errors
///
/// Returns `unresolvable_rev` when the revision does not resolve to a commit.
fn resolve_rev(repo_root: &Path, rev: &str, flag: &str) -> Result<String> {
    let output = git_output(
        repo_root,
        &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
    )
    .map_err(|_| CodegraphError::HistoryWindow {
        code: "unresolvable_rev",
        message: format!("{flag} revision {rev:?} does not resolve to a commit"),
    })?;
    let sha = output.trim().to_owned();
    if sha.is_empty() {
        return Err(CodegraphError::HistoryWindow {
            code: "unresolvable_rev",
            message: format!("{flag} revision {rev:?} does not resolve to a commit"),
        });
    }
    Ok(sha)
}

/// The per-run stamps on the `Repository` node (issue #224).
struct RepositoryStamp {
    /// The stamped `Repository` node (source snapshot + inferred valid time).
    node: GraphRecord,
    /// HEAD's committer date (or wall-clock fallback when HEAD is unborn),
    /// anchoring the producer envelope and every inferred valid time.
    transaction_time: String,
    /// Full SHA of HEAD when it resolves to a commit.
    head_sha: Option<String>,
}

/// Stamps the source snapshot on the `Repository` node (issue #224 extraction).
///
/// Without the snapshot, `eg freshness --graph history.graph.jsonl` and
/// `--at` queries with `--repo-path` always report `unknown` (BB1 / PR #186
/// follow-up); the stamped HEAD lets freshness detect `stale_head` after new
/// commits are added.
///
/// History replay reads only committed Git objects, so the snapshot records
/// the committed HEAD state with `dirty = false` (TT1): uncommitted
/// working-tree edits never enter the replayed graph, and stamping them dirty
/// would leave the store permanently `stale_dirty` even after the edits are
/// reverted with HEAD unchanged. Current working-tree dirtiness is detected
/// live at freshness-check time instead.
///
/// The transaction time is derived from HEAD's committer date, not
/// wall-clock, so repeated scans of an unchanged repository stay byte-stable
/// across a seconds boundary (TT3 / the history replay determinism contract).
fn repository_stamp(
    repo_root: &Path,
    repository_id: &str,
    repository: GraphRecord,
) -> Result<RepositoryStamp> {
    let head = identity::working_tree_head(repo_root);
    let head_sha = match &head {
        SnapshotHead::Commit { sha } => Some(sha.clone()),
        _ => None,
    };
    let transaction_time = match &head_sha {
        Some(sha) => commit_metadata(repo_root, sha)?.committed_at,
        None => PROCESS_STARTED_AT.clone(),
    };
    let snapshot = SourceSnapshotPayload {
        head,
        dirty: false,
        repository_id: repository_id.to_owned(),
        scanned_at: transaction_time.clone(),
    };
    let node = repository
        .with_valid_time_inferred(&transaction_time)
        .with_source_snapshot(snapshot);
    Ok(RepositoryStamp {
        node,
        transaction_time,
        head_sha,
    })
}

/// Builds the deterministic `HistoryReplay` producer envelope (issue #224
/// extraction).
///
/// `code_graph_producer` sets `producer_started_at` from the wall-clock
/// `PROCESS_STARTED_AT`, which would make two `scan-history` runs of the same
/// unchanged repository in separate processes differ (CCC1). History replay
/// is committed-state-only, so the envelope is anchored to the same
/// deterministic HEAD-committer transaction time as the snapshot.
fn history_producer(languages: &[crate::languages::Language], transaction_time: &str) -> Producer {
    let mut producer = code_graph_producer(languages);
    producer.producer_kind = ProducerKind::HistoryReplay;
    producer.producer_started_at.clear();
    producer.producer_started_at.push_str(transaction_time);
    producer
}

/// Stable ID of the history-replay tip node for a repository (issue #224).
///
/// The ID folds in only the repository identity, never the tip SHA: a
/// resumed replay replaces the previous tip node in place, so every store
/// holds exactly one tip per repository.
#[must_use]
pub fn history_replay_tip_id(repository_id: &str) -> String {
    stable_id(&["node", "history-replay-tip", repository_id])
}

/// The stable ID of the `HistoryReplayWindow` node `payload` describes for
/// `repository_id`. The payload names no repository, so this is also how a
/// reader tells whose window a stored node is.
///
/// The ID folds in the window semantics (form and normalized bounds), not
/// just the selected endpoints: different window forms can select the same
/// oldest/newest commits (e.g. `--max-commits 3` versus `--since <t>`), and
/// each must remain a distinct node.
#[must_use]
pub fn history_replay_window_id(
    repository_id: &str,
    payload: &crate::ir::HistoryReplayWindowPayload,
) -> String {
    let max_commits = payload
        .max_commits
        .map(|n| n.to_string())
        .unwrap_or_default();
    let mut parts = vec![
        "node",
        "history-replay-window",
        repository_id,
        &payload.window,
        &max_commits,
        payload.since_instant.as_deref().unwrap_or(""),
        payload.from_rev.as_deref().unwrap_or(""),
        payload.to_rev.as_deref().unwrap_or(""),
        payload.from_sha.as_deref().unwrap_or(""),
        payload.to_sha.as_deref().unwrap_or(""),
        &payload.oldest_commit_sha,
        &payload.newest_commit_sha,
    ];
    // A first-parent window is another window than a topo one of the
    // same bounds (issue #651). The default keeps its old ID.
    if payload.first_parent {
        parts.push("first-parent");
    }
    stable_id(&parts)
}

/// Builds the `HistoryReplayWindow` node of `payload` and its `Repository
/// CONTAINS` edge (issue #256).
fn history_replay_window_records(
    repository_id: &str,
    payload: crate::ir::HistoryReplayWindowPayload,
    transaction_time: &str,
) -> (GraphRecord, GraphRecord) {
    let window_id = history_replay_window_id(repository_id, &payload);
    let summary = format!(
        "History replay window '{}' selected {} commit{}",
        payload.window,
        payload.selected_commit_count,
        if payload.selected_commit_count == 1 {
            ""
        } else {
            "s"
        },
    );
    let node = GraphRecord::node(
        window_id.clone(),
        NodeKind::HistoryReplayWindow,
        None,
        None,
        None,
        summary,
    )
    .with_history_replay_window(payload)
    .with_valid_time_inferred(transaction_time);
    let edge = GraphRecord::edge(
        EdgeLabel::Contains,
        repository_id.to_owned(),
        window_id,
        Some("1.0".to_owned()),
        "Repository contains history replay window summary".to_owned(),
    );
    (node, edge)
}

/// Builds the `HistoryReplayTip` node and its `Repository CONTAINS` edge for
/// a replay covering `covered_commit_count` commits and ending at
/// `tip_commit` (issue #224).
///
/// The node mirrors the `HistoryReplayWindow` metadata-node convention
/// (issue #256): the payload carries the facts, the node's valid time is the
/// replay's deterministic transaction time, and the edge attributes the tip
/// to its repository so it is never an orphan.
fn history_replay_tip_records(
    repository_id: &str,
    tip_commit: &GitCommit,
    covered_commit_count: usize,
    walk: HistoryWalk,
    transaction_time: &str,
) -> (GraphRecord, GraphRecord) {
    let tip_id = history_replay_tip_id(repository_id);
    let payload = HistoryReplayTipPayload {
        repository_id: repository_id.to_owned(),
        tip_sha: tip_commit.sha.clone(),
        covered_commit_count,
        tip_committed_at: tip_commit.committed_at.clone(),
        first_parent: walk.is_first_parent(),
    };
    let summary = format!(
        "History replay tip for {repository_id}: commit {} ({}), covering {covered_commit_count} commit{}",
        tip_commit.short_sha(),
        tip_commit.committed_at,
        if covered_commit_count == 1 { "" } else { "s" },
    );
    let tip_node = GraphRecord::node(
        tip_id.clone(),
        NodeKind::HistoryReplayTip,
        None,
        None,
        Some(format!("history replay tip {}", tip_commit.short_sha())),
        summary,
    )
    .with_history_replay_tip(payload)
    .with_valid_time_inferred(transaction_time);
    let tip_edge = GraphRecord::edge(
        EdgeLabel::Contains,
        repository_id.to_owned(),
        tip_id,
        Some("1.0".to_owned()),
        "Repository contains history replay tip".to_owned(),
    )
    .with_valid_time_inferred(transaction_time);
    (tip_node, tip_edge)
}

/// A resume frontier for an incremental history replay (issue #224).
///
/// Produced by [`history_resume_point`] from a prior full replay's records:
/// it names the per-repository identity, the stored tip commit, and carries
/// the prior record set so [`scan_repository_history_resumed`] can merge the
/// new commits' records with it.
#[derive(Debug, Clone)]
pub struct HistoryResumePoint {
    /// Repository identity the tip belongs to; resume points never cross
    /// repository identities, even inside a shared multi-repo store.
    pub repository_id: String,
    /// Full SHA of the newest commit covered by the prior replay.
    pub tip_sha: String,
    /// Number of commits the prior replay covered.
    pub covered_commit_count: usize,
    /// How the prior replay walked the history (issue #651). The resume
    /// walks the new commits the same way.
    pub walk: HistoryWalk,
    /// The prior replay's record set. Per-run stamps (the `Repository` node,
    /// the tip node and its edge) are re-derived on resume, so they are
    /// carried along and replaced rather than pre-stripped.
    pub prior_records: Vec<GraphRecord>,
}

/// Outcome of an incremental history replay (issue #224).
#[derive(Debug)]
pub struct HistoryResumeOutcome {
    /// The merged graph: the resumed repository's prior records with fresh
    /// per-run stamps, plus the new commits' records — byte-identical to a
    /// full replay's output for that repository. Other repositories'
    /// records in a shared multi-repo frontier pass through untouched.
    pub graph: Graph,
    /// Commits read from Git and replayed in this run.
    pub processed: usize,
    /// Commits already covered by the prior replay (its
    /// `covered_commit_count`).
    pub skipped: usize,
    /// Full SHA of the new tip commit (`HEAD` after the replay).
    pub new_tip_sha: String,
    /// Full SHA of the prior replay's tip, the commit the first new commit
    /// is delta-encoded against.
    pub prior_tip_sha: String,
    /// Full SHAs of the replayed new commits, in replay order. Their records
    /// in `graph` are full copies; the caller delta-encodes them after
    /// redaction with [`crate::history_delta::encode_resumed`].
    pub new_commit_shas: Vec<String>,
}

/// Returns the repository identities of all history-replay tips in `records`.
///
/// Used to distinguish a foreign frontier (`repository_identity_mismatch`:
/// the frontier is a valid frontier, but for another repository) from a
/// frontier with no tip at all (`no_resume_point`).
#[must_use]
pub fn history_replay_tip_repository_ids(records: &[GraphRecord]) -> Vec<String> {
    let mut ids = Vec::new();
    for record in records {
        if let GraphRecord::Node {
            kind,
            history_replay_tip,
            ..
        } = record
            && *kind == NodeKind::HistoryReplayTip
            && let Some(tip) = history_replay_tip
        {
            let id = tip.repository_id.clone();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids
}

/// Extracts the resume frontier for `repository_id` from a prior replay's
/// records (issue #224).
///
/// Returns `None` when no `HistoryReplayTip` node is `CONTAINS`-attached to
/// the repository — windowed replays (issue #256) deliberately record no tip,
/// so a windowed store is never a valid resume frontier, and neither is a
/// plain `scan` graph.
#[must_use]
pub fn history_resume_point(
    records: &[GraphRecord],
    repository_id: &str,
) -> Option<HistoryResumePoint> {
    let (tip_sha, covered_commit_count, walk) = resume_tip(records, repository_id)?;
    Some(HistoryResumePoint {
        repository_id: repository_id.to_owned(),
        tip_sha,
        covered_commit_count,
        walk,
        prior_records: records.to_vec(),
    })
}

/// [`history_resume_point`] that takes the records instead of copying them.
///
/// A frontier of a long history is gigabytes in memory, and the copy held
/// it twice (issue #651). Answers the records back when they hold no
/// resume point.
///
/// # Errors
///
/// Returns `records` unchanged when they hold no tip for `repository_id`
/// attached to its repository.
pub fn into_history_resume_point(
    records: Vec<GraphRecord>,
    repository_id: &str,
) -> std::result::Result<HistoryResumePoint, Vec<GraphRecord>> {
    let Some((tip_sha, covered_commit_count, walk)) = resume_tip(&records, repository_id) else {
        return Err(records);
    };
    Ok(HistoryResumePoint {
        repository_id: repository_id.to_owned(),
        tip_sha,
        covered_commit_count,
        walk,
        prior_records: records,
    })
}

/// The tip SHA, covered count and walk of the resume tip of
/// `repository_id` in `records`, if one is attached to its repository.
fn resume_tip(
    records: &[GraphRecord],
    repository_id: &str,
) -> Option<(String, usize, HistoryWalk)> {
    let tip_id = history_replay_tip_id(repository_id);
    let tip = records
        .iter()
        .find(|record| record.id() == tip_id)?
        .history_replay_tip()?;
    // The tip only counts when it is attached to the repository: a tip node
    // without the `Repository CONTAINS` edge is not a frontier.
    let attached = records.iter().any(|record| {
        matches!(
            record,
            GraphRecord::Edge {
                label: EdgeLabel::Contains,
                source,
                target,
                ..
            } if source == repository_id && target == &tip_id
        )
    });
    if !attached {
        return None;
    }
    Some((
        tip.tip_sha.clone(),
        tip.covered_commit_count,
        HistoryWalk::from_first_parent(tip.first_parent),
    ))
}

/// Returns `true` when `tip_sha` is an ancestor of the current `HEAD`
/// (issue #224).
///
/// Uses `git merge-base --is-ancestor`, which reports via exit status only
/// (0 = ancestor, 1 = not, anything else = a real failure). Read-only:
/// `GIT_OPTIONAL_LOCKS=0` and no index or config writes, so the caller's
/// checkout is never mutated.
fn tip_is_ancestor_of_head(repo_root: &Path, tip_sha: &str) -> Result<bool> {
    let args = ["merge-base", "--is-ancestor", tip_sha, "HEAD"];
    let status = crate::git_command::git()
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|source| CodegraphError::GitCommand {
            command: command_display(repo_root, &args),
            message: source.to_string(),
        })?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(CodegraphError::GitCommand {
            command: command_display(repo_root, &args),
            message: format!("merge-base --is-ancestor exited with status {status}"),
        }),
    }
}

/// Lists the commits strictly after `tip_sha` up to `HEAD`, oldest first
/// (issue #224).
///
/// The range resolves through the same `rev-list --reverse --topo-order`
/// invocation as the full replay's [`list_commits`], so the new commits are
/// replayed in exactly the order a full replay would emit them.
fn list_new_commits(repo_root: &Path, tip_sha: &str, walk: HistoryWalk) -> Result<Vec<GitCommit>> {
    let range = format!("{tip_sha}..HEAD");
    let mut args = vec!["rev-list", "--reverse", "--topo-order"];
    args.extend(walk.rev_list_flag());
    args.push(&range);
    let output = git_output(repo_root, &args)?;
    let mut commits = output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|sha| commit_metadata(repo_root, sha.trim()))
        .collect::<Result<Vec<GitCommit>>>()?;
    walk.mark(&mut commits);
    Ok(commits)
}

/// For a first-parent resume, the first-parent chain of `HEAD`, which a
/// fresh replay replays; `None` for a topo resume.
///
/// # Errors
///
/// `history_tip_off_trunk` when the tip of a first-parent frontier is not on
/// that chain (issue #651): it was made on a branch that merged as a later
/// parent. It is still an ancestor of `HEAD`, but a fresh first-parent
/// replay never visits it, so extending it would write that branch's
/// commits. A full replay is the recovery.
fn trunk_of(
    repo_root: &Path,
    walk: HistoryWalk,
    tip_sha: &str,
) -> Result<Option<BTreeSet<String>>> {
    if !walk.is_first_parent() {
        return Ok(None);
    }
    let chain = first_parent_chain(repo_root)?;
    if !chain.contains(tip_sha) {
        let short = tip_sha.chars().take(8).collect::<String>();
        return Err(CodegraphError::HistoryResume {
            code: "history_tip_off_trunk",
            message: format!(
                "stored history tip {short} is not on the first-parent chain of HEAD (it merged as a later parent); a first-parent resume cannot extend it. Recovery: run a full scan-history --first-parent without --resume-from",
            ),
        });
    }
    Ok(Some(chain))
}

/// The commits a fresh first-parent replay of `HEAD` replays: its whole
/// first-parent chain (issue #651). A resume drops a `PARENT_OF` edge to
/// any other commit exactly as the fresh replay does.
fn first_parent_chain(repo_root: &Path) -> Result<BTreeSet<String>> {
    let output = git_output(repo_root, &["rev-list", "--first-parent", "HEAD"])?;
    Ok(output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Returns `true` when `record` is one of the per-run stamps that a resumed
/// replay re-derives at the new `HEAD`: the `Repository` node, the
/// `HistoryReplayTip` node, or the `Repository CONTAINS HistoryReplayTip`
/// edge (issue #224).
fn is_resume_stamp(record: &GraphRecord, repository_id: &str, tip_id: &str) -> bool {
    if record.id() == repository_id || record.id() == tip_id {
        return true;
    }
    matches!(
        record,
        GraphRecord::Edge {
            label: EdgeLabel::Contains,
            source,
            target,
            ..
        } if source == repository_id && target == tip_id
    )
}

/// Incrementally extends a prior full history replay with only the commits
/// that landed after its tip (issue #224).
///
/// The prior replay's records are merged with the new commits' records —
/// replayed by the exact same [`replay_commit`] builder a full replay uses —
/// and the per-run stamps (the `Repository` node, the tip node and its edge,
/// the producer envelope) are re-derived at the new `HEAD`. The merged
/// record set is byte-identical to a fresh full replay of the resumed
/// repository; a zero-new-commit resume is a no-op that converges
/// byte-for-byte with the frontier. Other repositories' records in a
/// shared multi-repo frontier pass through the merge untouched (AC4).
///
/// The resume point is keyed per repository identity: presenting another
/// repository's frontier is rejected with `repository_identity_mismatch`.
/// When the stored tip is no longer an ancestor of `HEAD` the history was
/// rewritten (force-push or rebase) and resuming would fork the timeline;
/// the run fails with the machine-readable code `history_rewrite_detected`
/// and the documented recovery is a full replay.
///
/// History replay reads only committed Git objects, so the caller's checkout
/// is never mutated.
///
/// # Errors
///
/// Returns an error when the repository path is invalid, Git is unavailable,
/// a reachable source blob cannot be read, the resume point belongs
/// to another repository, or the stored tip is not an ancestor of `HEAD`.
/// Blobs that cannot be decoded or parsed at all are skipped with a
/// diagnostic, never an abort.
pub fn scan_repository_history_resumed(
    repo_path: impl AsRef<Path>,
    repo_id_override: Option<&str>,
    resume: HistoryResumePoint,
) -> Result<HistoryResumeOutcome> {
    std::sync::LazyLock::force(&PROCESS_STARTED_AT);
    let repo_root = repo_path.as_ref();
    validate_repository(repo_root)?;

    let repo_identity = identity::compute_repository_identity(repo_root, repo_id_override);
    let (repository_id, repository) = repository_record_from_identity(&repo_identity);
    if resume.repository_id != repository_id {
        return Err(CodegraphError::HistoryResume {
            code: "repository_identity_mismatch",
            message: format!(
                "resume point belongs to repository {}; current repository is {repository_id}; resume points never cross repository identities",
                resume.repository_id,
            ),
        });
    }

    // Rewritten history invalidates the frontier: resuming past a
    // force-push or rebase would fork the timeline. The check is read-only.
    if !tip_is_ancestor_of_head(repo_root, &resume.tip_sha)? {
        let short = resume.tip_sha.chars().take(8).collect::<String>();
        return Err(CodegraphError::HistoryResume {
            code: "history_rewrite_detected",
            message: format!(
                "stored history tip {short} is not an ancestor of HEAD; the repository history was rewritten (force-push or rebase). Recovery: run a full scan-history without --resume-from",
            ),
        });
    }

    let walk = resume.walk;
    let replayed_shas = trunk_of(repo_root, walk, &resume.tip_sha)?;
    let new_commits = list_new_commits(repo_root, &resume.tip_sha, walk)?;
    let stamp = repository_stamp(repo_root, &repository_id, repository)?;
    let transaction_time = stamp.transaction_time.clone();
    let tip_id = history_replay_tip_id(&repository_id);

    // Merge: keep every prior record except the per-run stamps, which are
    // re-emitted below at the new HEAD. The resumed repository's records
    // get the re-derived producer envelope at the end; other repositories'
    // records in a shared multi-repo frontier pass through byte-untouched
    // (AC4) — see `stamp_resumed_repository`.
    let mut graph = Graph::new();
    for record in resume.prior_records {
        if !is_resume_stamp(&record, &repository_id, &tip_id) {
            graph.push(record);
        }
    }
    graph.push(stamp.node);

    let mut memo = ReplayMemo::default();
    for commit in &new_commits {
        replay_commit(
            repo_root,
            &repository_id,
            commit,
            replayed_shas.as_ref(),
            &mut memo,
            &mut graph,
        )?;
    }

    // The new tip is HEAD; the ancestry check above guarantees HEAD resolves
    // to a commit, so the fallback only guards the unrepresentable.
    let new_head = match stamp.head_sha {
        Some(sha) => commit_metadata(repo_root, &sha)?,
        None => commit_metadata(repo_root, &resume.tip_sha)?,
    };
    let (tip_node, tip_edge) = history_replay_tip_records(
        &repository_id,
        &new_head,
        resume.covered_commit_count + new_commits.len(),
        walk,
        &transaction_time,
    );
    graph.push(tip_node);
    graph.push(tip_edge);

    let producer = history_producer(&crate::languages_in_graph(&graph), &transaction_time);
    Ok(HistoryResumeOutcome {
        graph: stamp_resumed_repository(graph, &producer, &repository_id),
        processed: new_commits.len(),
        skipped: resume.covered_commit_count,
        new_tip_sha: new_head.sha,
        prior_tip_sha: resume.tip_sha,
        new_commit_shas: new_commits
            .iter()
            .map(|commit| commit.sha.clone())
            .collect(),
    })
}

/// Re-stamps the producer envelope after a resumed replay (issue #224).
///
/// The envelope is re-derived at the new `HEAD` — `producer_started_at`
/// and the language inventory move with it — but ONLY the resumed
/// repository's records are re-stamped. Records belonging to other
/// repositories in a shared multi-repo frontier pass through
/// byte-untouched (AC4).
///
/// Ownership is structural: each replay's records form the connected
/// subgraph rooted at its `Repository` node, and every per-commit record
/// carries its commit's SHA as `temporal.git_commit`. A record is foreign
/// when it is reachable from another repository's node or its commit SHA
/// belongs to another repository's commits. Records attributable to
/// neither (only possible for records with no edges and no temporal
/// provenance) are treated as the resumed repository's own, which keeps
/// the single-repo resume byte-identical to a full replay.
fn stamp_resumed_repository(graph: Graph, producer: &Producer, repository_id: &str) -> Graph {
    let foreign = foreign_repository_record_ids(&graph, repository_id);
    let mut stamped = Graph::new();
    for record in graph.into_records() {
        if foreign.contains(record.id()) {
            stamped.push(record);
        } else {
            stamped.push(record.with_producer(producer.clone()));
        }
    }
    stamped
}

/// Returns the IDs of records belonging to a repository OTHER than
/// `repository_id` (issue #224, AC4).
///
/// Two structural signals, either of which marks a record foreign: graph
/// reachability from another repository's `Repository` node (undirected,
/// over edge endpoints — edge records themselves are included via their
/// own IDs), and per-commit temporal provenance (`temporal.git_commit`)
/// naming one of another repository's commits. The second signal covers
/// records with no edges at all, such as `Module`/`Import` syntax nodes
/// and non-UTF-8 `Diagnostic` nodes.
fn foreign_repository_record_ids(graph: &Graph, repository_id: &str) -> BTreeSet<String> {
    let mut other_roots: BTreeSet<&str> = BTreeSet::new();
    // Undirected adjacency over (edge id, source, target) triples, so edge
    // records are visited alongside their endpoints.
    let mut adjacency: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut by_id: BTreeMap<&str, &GraphRecord> = BTreeMap::new();
    for record in graph.records() {
        by_id.insert(record.id(), record);
        match record {
            GraphRecord::Node {
                id,
                kind: NodeKind::Repository,
                ..
            } if id.as_str() != repository_id => {
                other_roots.insert(id.as_str());
            }
            GraphRecord::Edge {
                id, source, target, ..
            } => {
                adjacency
                    .entry(id.as_str())
                    .or_default()
                    .extend([source.as_str(), target.as_str()]);
                adjacency
                    .entry(source.as_str())
                    .or_default()
                    .push(id.as_str());
                adjacency
                    .entry(target.as_str())
                    .or_default()
                    .push(id.as_str());
            }
            GraphRecord::Node { .. } | GraphRecord::Tombstone { .. } => {}
        }
    }

    // Another repository's commits: the targets of its `Repository
    // CONTAINS` edges, identified by their `temporal.git_commit`.
    let mut other_commit_shas: BTreeSet<&str> = BTreeSet::new();
    for record in graph.records() {
        if let GraphRecord::Edge {
            label: EdgeLabel::Contains,
            source,
            target,
            ..
        } = record
            && other_roots.contains(source.as_str())
            && let Some(commit_sha) = by_id
                .get(target.as_str())
                .and_then(|target_record| record_git_commit(target_record))
        {
            other_commit_shas.insert(commit_sha);
        }
    }

    let mut foreign: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<&str> = other_roots.into_iter().collect();
    while let Some(id) = stack.pop() {
        if !foreign.insert(id.to_owned()) {
            continue;
        }
        if let Some(neighbors) = adjacency.get(id) {
            stack.extend(neighbors.iter().copied());
        }
    }
    for record in graph.records() {
        if let Some(commit_sha) = record_git_commit(record)
            && other_commit_shas.contains(commit_sha)
        {
            foreign.insert(record.id().to_owned());
        }
    }
    foreign
}

/// The commit SHA a record's temporal provenance attributes it to, if any
/// (issue #224).
fn record_git_commit(record: &GraphRecord) -> Option<&str> {
    match record {
        GraphRecord::Node {
            temporal: Some(temporal),
            ..
        }
        | GraphRecord::Edge {
            temporal: Some(temporal),
            ..
        } => Some(temporal.git_commit.as_str()),
        _ => None,
    }
}

/// Replays ONE commit into `graph`: the `Commit` node, its `Change` records,
/// every indexed source's syntax records, and the repo-wide cross-file passes
/// — all stamped with the commit's temporal provenance (issue #224).
///
/// This is the exact per-commit body the full-history loop always ran,
/// extracted so a resumed replay can run the same builder over only the new
/// commits. The emitted records are a pure function of the commit (its SHA,
/// parents, and parent trees); the manifest-OID memo is order-independent.
/// Slice-scoped passes key off `graph.records().len()` at slice start, so
/// they stay correct when already-represented records precede the new commits
/// in the graph.
///
/// # Errors
///
/// Returns an error when a reachable source blob cannot be read or a
/// Git object command fails. Blobs that cannot be decoded or parsed at
/// all are skipped with a diagnostic, never an abort.
fn replay_commit(
    repo_root: &Path,
    repository_id: &str,
    commit: &GitCommit,
    replayed_shas: Option<&BTreeSet<String>>,
    memo: &mut ReplayMemo,
    graph: &mut Graph,
) -> Result<()> {
    let commit_id = replay_commit_node(repository_id, commit, replayed_shas, graph);
    // Attribution covers this commit's `Change` records too (they carry a
    // path), so its slice opens BEFORE them — earlier than the
    // resolution-labeling slice below, which must see only the replayed
    // source records.
    let commit_attribution_start = graph.records().len();
    let (change_ids_by_path, deleted_paths) =
        replay_commit_changes(repo_root, repository_id, commit, &commit_id, graph)?;
    let (attribution, commit_records_start) = replay_commit_sources(
        repo_root,
        repository_id,
        commit,
        &change_ids_by_path,
        &commit_id,
        memo,
        graph,
    )?;
    push_cross_file_records(
        repository_id,
        commit,
        &memo.facts,
        &mut memo.cross_file,
        &mut memo.calls,
        graph,
    );
    replay_commit_cross_file_passes(
        repository_id,
        commit,
        &memo.facts,
        &memo.calls,
        &attribution,
        commit_attribution_start,
        commit_records_start,
        graph,
    );
    replay_commit_deleted_paths(
        repo_root,
        commit,
        &deleted_paths,
        commit_attribution_start,
        commit_records_start,
        &mut memo.manifests,
        graph,
    )?;
    Ok(())
}

/// Pushes the `Commit` node, its `Repository CONTAINS` edge, and one
/// `ParentOf` edge per parent (issue #224).
///
/// `replayed_shas` is the commit set of a windowed replay (issue #256): a
/// parent outside it is never replayed, so no `Commit` node exists for it and
/// a `ParentOf` edge from it would dangle — `eg validate` flags it and embedded
/// ingest rejects the batch. Such parents are left to the commit's
/// `git_parent_commits` temporal field instead, and the `HistoryReplayWindow`
/// node already records where the window cuts. `None` (a full or resumed
/// replay, where every parent is in the graph) keeps every parent edge.
///
/// Returns the commit node's stable ID so later phases can wire edges to it.
fn replay_commit_node(
    repository_id: &str,
    commit: &GitCommit,
    replayed_shas: Option<&BTreeSet<String>>,
    graph: &mut Graph,
) -> String {
    let commit_record = commit_record(repository_id, commit);
    let commit_id = commit_record.id().to_owned();
    graph.push(commit_record);
    graph.push(GraphRecord::edge(
        EdgeLabel::Contains,
        repository_id.to_owned(),
        commit_id.clone(),
        Some("1.0".to_owned()),
        format!("Repository contains commit {}", commit.short_sha()),
    ));

    for parent in &commit.parents {
        if replayed_shas.is_some_and(|replayed| !replayed.contains(parent)) {
            continue;
        }
        let parent_id = stable_id(&["node", "commit", repository_id, parent]);
        graph.push(
            GraphRecord::edge(
                EdgeLabel::ParentOf,
                parent_id,
                commit_id.clone(),
                Some("1.0".to_owned()),
                format!(
                    "Commit {} is parent of {}",
                    short_sha(parent),
                    commit.short_sha()
                ),
            )
            .with_temporal(commit.temporal()),
        );
    }
    commit_id
}

/// Pushes one `Change` node plus its `Commit CONTAINS` edge per `diff-tree`
/// entry (issue #224).
///
/// Returns the change-node IDs keyed by path (for `ChangedIn` wiring) and
/// the set of deleted paths. A deleted path's `Change` record describes the
/// parent tree, not this one (issue #117), so deletions are re-attributed
/// against the parent tree by [`replay_commit_deleted_paths`].
///
/// # Errors
///
/// Returns an error when the `diff-tree` Git command fails.
fn replay_commit_changes(
    repo_root: &Path,
    repository_id: &str,
    commit: &GitCommit,
    commit_id: &str,
    graph: &mut Graph,
) -> Result<(BTreeMap<String, String>, BTreeSet<String>)> {
    let mut change_ids_by_path = BTreeMap::new();
    let mut deleted_paths: BTreeSet<String> = BTreeSet::new();
    for change in list_changes(repo_root, commit)? {
        if change.status.starts_with('D') {
            deleted_paths.insert(change.path.clone());
        }
        let change_record = change_record(repository_id, commit, &change);
        let change_id = change_record.id().to_owned();
        change_ids_by_path.insert(change.path.clone(), change_id.clone());
        graph.push(change_record);
        graph.push(
            GraphRecord::edge(
                EdgeLabel::Contains,
                commit_id.to_owned(),
                change_id.clone(),
                Some("1.0".to_owned()),
                format!(
                    "Commit {} contains change {}",
                    commit.short_sha(),
                    change.path
                ),
            )
            .with_temporal(commit.temporal()),
        );
    }
    Ok((change_ids_by_path, deleted_paths))
}

/// Replays the commit's tree: one `ls-tree` pass yields both the indexed
/// sources and the Cargo manifests (issue #117), and each source's syntax
/// records are pushed with the commit's temporal provenance (issue #224).
///
/// Leaves the tree's per-file facts for the cross-file passes in
/// [`ReplayMemo::facts`] and returns this commit's crate-attribution index
/// and the slice start of the pushed source records. The resolution-labeling passes must see only this commit's
/// slice: the same stable edge ID can recur across commits with different
/// in-repo definition sets (issue #134).
///
/// # Errors
///
/// Returns an error when the `ls-tree` Git command fails or a reachable
/// blob cannot be read. Blobs that cannot be decoded or parsed at all are
/// skipped with a diagnostic, never an abort.
fn replay_commit_sources(
    repo_root: &Path,
    repository_id: &str,
    commit: &GitCommit,
    change_ids_by_path: &BTreeMap<String, String>,
    commit_id: &str,
    memo: &mut ReplayMemo,
    graph: &mut Graph,
) -> Result<(CrateAttributionIndex, usize)> {
    let commit_tree = list_commit_tree(repo_root, &commit.sha)?;
    let attribution = commit_crate_attribution_index(
        repo_root,
        &commit.sha,
        &commit_tree.manifests,
        &mut memo.manifests,
    );
    // Records pushed from here on belong to this commit's replayed tree.
    let commit_records_start = graph.records().len();
    advance_source_memo(repo_root, repository_id, commit, &commit_tree, memo)?;
    let temporal = commit.temporal();
    for (path, _) in &commit_tree.sources {
        let Some(entry) = memo.sources.get(path) else {
            continue;
        };
        let records = match &entry.1 {
            BlobExtraction::Extracted(records) => records,
            BlobExtraction::NonUtf8 => {
                replay_non_utf8_diagnostic(repository_id, commit, path, graph);
                continue;
            }
            BlobExtraction::Unparseable => {
                replay_unparseable_diagnostic(repository_id, commit, path, graph);
                continue;
            }
            BlobExtraction::SyntaxTooDeep => {
                replay_skip_diagnostic(
                    repository_id,
                    commit,
                    path,
                    graph,
                    "syntax_too_deep",
                    crate::SYNTAX_TOO_DEEP_SUMMARY,
                );
                continue;
            }
            BlobExtraction::NameTooLong => {
                replay_skip_diagnostic(
                    repository_id,
                    commit,
                    path,
                    graph,
                    "name_too_long",
                    crate::NAME_TOO_LONG_SUMMARY,
                );
                continue;
            }
        };
        let change_id = change_ids_by_path.get(path);
        for record in records {
            let mut record = record.clone();
            record.set_temporal(temporal.clone());
            if is_temporal_change_target(&record) {
                let source_id = record.id().to_owned();
                graph.push(record);
                if let Some(change_id) = change_id {
                    graph.push(
                        GraphRecord::edge(
                            EdgeLabel::ChangedIn,
                            source_id.clone(),
                            commit_id.to_owned(),
                            Some("1.0".to_owned()),
                            format!("{path} changed in commit {}", commit.short_sha()),
                        )
                        .with_temporal(commit.temporal()),
                    );
                    graph.push(
                        GraphRecord::edge(
                            EdgeLabel::ChangedIn,
                            source_id,
                            change_id.clone(),
                            Some("1.0".to_owned()),
                            format!("{path} changed in change {}", commit.short_sha()),
                        )
                        .with_temporal(commit.temporal()),
                    );
                }
            } else {
                graph.push(record);
            }
        }
    }
    Ok((attribution, commit_records_start))
}

/// Advances `memo.sources` to `commit_tree`'s sources: an unchanged
/// `(path, blob OID)` keeps its extraction, anything else is extracted from
/// the commit, and paths the tree no longer has are dropped, so the memo holds
/// exactly this tree's extractions. Clears `memo.cross_file` unless the
/// tree's source set equals the previous tree's.
///
/// # Errors
///
/// Returns an error when a changed blob cannot be read (see
/// [`extract_committed_blob`]).
fn advance_source_memo(
    repo_root: &Path,
    repository_id: &str,
    commit: &GitCommit,
    commit_tree: &CommitTree,
    memo: &mut ReplayMemo,
) -> Result<bool> {
    // Entries for paths this tree no longer has are dropped as the memo
    // advances, so it holds at most one tree's extractions.
    let mut previous = std::mem::take(&mut memo.sources);
    // Whether this tree's `(path, blob OID)` set equals the previous tree's:
    // every source reused from the memo and none left over. Facts are a pure
    // function of those pairs, so the tree-wide cross-file passes may reuse
    // the previous commit's output (see `ReplayMemo::cross_file`).
    let mut sources_unchanged = true;
    let mut reused: Vec<Option<BlobExtraction>> = Vec::with_capacity(commit_tree.sources.len());
    let mut changed: Vec<&str> = Vec::new();
    for (path, oid) in &commit_tree.sources {
        match previous.remove(path) {
            Some((memo_oid, extraction)) if memo_oid == *oid => reused.push(Some(extraction)),
            _ => {
                sources_unchanged = false;
                reused.push(None);
                changed.push(path);
            }
        }
    }
    // Extraction is a pure function of the blob, so changed blobs are read
    // and parsed in parallel; results are consumed in tree order, so the
    // memo, and the first error reported, are what a sequential walk gives.
    let mut extracted =
        extract_committed_blobs(repo_root, repository_id, commit, &changed).into_iter();
    for ((path, oid), slot) in commit_tree.sources.iter().zip(reused) {
        // A reused blob keeps its `memo.facts` entry as it is.
        let extraction = if let Some(extraction) = slot {
            extraction
        } else {
            let (extraction, facts) = extracted
                .next()
                .unwrap_or_else(|| unreachable!("one extraction per changed path"))?;
            if facts.is_empty() {
                memo.facts.remove(path);
            } else {
                memo.facts.insert(path.clone(), facts);
            }
            extraction
        };
        memo.sources
            .entry(path.clone())
            .or_insert_with(|| (oid.clone(), extraction));
    }
    // Paths this tree no longer has drop their facts with their extraction.
    for path in previous.keys() {
        memo.facts.remove(path);
    }
    let unchanged = sources_unchanged && previous.is_empty();
    if !unchanged {
        memo.cross_file = None;
    }
    Ok(unchanged)
}

/// The commit-independent outcome of extracting one committed source blob.
///
/// Everything here is a pure function of the blob's repo-relative path, its
/// bytes and the replay's repository ID; the commit's temporal provenance and
/// skip diagnostics are applied per commit by the caller.
#[derive(Debug)]
enum BlobExtraction {
    /// Syntax records, not yet temporally stamped. The blob's cross-file
    /// facts live in [`ReplayMemo::facts`], so a commit can read the whole
    /// tree's facts without copying them.
    Extracted(Vec<GraphRecord>),
    /// The blob is not valid UTF-8 (issue #438).
    NonUtf8,
    /// The extractor could not parse the blob at all.
    Unparseable,
    /// The blob's syntax tree exceeds the depth budget.
    SyntaxTooDeep,
    /// A name or an inherited `cfg` condition in the blob is too long.
    NameTooLong,
}

/// Per-replay memos: manifest outcomes by blob OID, and source extractions
/// keyed by `(path, blob OID)`.
///
/// Most commits change a handful of files, yet each replays its whole tree.
/// Extraction is a pure function of path, blob bytes and repository ID
/// (all three are fixed by the key within one replay), so an unchanged blob
/// at an unchanged path reuses the previous commit's extraction instead of
/// spawning `git show` and re-parsing. The memo advances with each tree and
/// keeps only that tree's paths, so it never holds more than one tree.
#[derive(Debug, Default)]
struct ReplayMemo {
    /// Manifest-parse outcomes keyed by blob OID (issue #117).
    manifests: BTreeMap<String, ManifestParseOutcome>,
    /// The previous tree's source extractions: path -> (blob OID, outcome).
    sources: BTreeMap<String, (String, BlobExtraction)>,
    /// The previous tree's tree-wide cross-file records (CALLS, IMPLEMENTS
    /// and macro passes), not yet temporally stamped.
    ///
    /// Those passes read only the repository ID and the per-file facts, and
    /// the facts are a pure function of the tree's `(path, blob OID)` pairs.
    /// [`replay_commit_sources`] clears this whenever the tree's source set
    /// differs from the previous tree's in any path or OID, so a value here
    /// is always exactly what the passes would compute for the current tree.
    /// Commits that touch no source file (docs, CI, lockfiles) reuse it.
    cross_file: Option<Vec<GraphRecord>>,
    /// The current tree's non-empty cross-file facts by path: exactly the
    /// `facts_by_file` map the cross-file passes read.
    ///
    /// [`advance_source_memo`] keeps it in step with `sources`: a reused
    /// `(path, blob OID)` keeps its entry, a freshly extracted blob replaces
    /// it (or removes it when the blob has no facts or did not extract), and
    /// a path the tree no longer has loses it. Only the changed blobs' facts
    /// are touched, instead of the whole tree being cloned into a fresh map
    /// at every commit.
    facts: BTreeMap<String, crate::languages::cross_file::FileFacts>,
    /// Per-file call resolution carried from commit to commit (see
    /// [`crate::languages::cross_file::incremental`]).
    calls: crate::languages::cross_file::incremental::IncrementalCallResolver,
}

/// [`extract_committed_blob`] over `paths`, spread across the available
/// cores; results are in `paths` order.
fn extract_committed_blobs(
    repo_root: &Path,
    repository_id: &str,
    commit: &GitCommit,
    paths: &[&str],
) -> Vec<Result<(BlobExtraction, crate::languages::cross_file::FileFacts)>> {
    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(paths.len());
    if threads <= 1 {
        return paths
            .iter()
            .map(|path| extract_committed_blob(repo_root, repository_id, commit, path))
            .collect();
    }
    let chunk = paths.len().div_ceil(threads);
    std::thread::scope(|scope| {
        // Spawn every worker before joining any, so the chunks run in parallel.
        #[allow(clippy::needless_collect)]
        let handles: Vec<_> = paths
            .chunks(chunk)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|path| extract_committed_blob(repo_root, repository_id, commit, path))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
            })
            .collect()
    })
}

/// Reads one committed source blob and extracts it, mapping the skip classes
/// to [`BlobExtraction`] variants. The blob's cross-file facts come back
/// beside it (empty for a skipped blob).
///
/// # Errors
///
/// Returns an error when the blob cannot be read or extraction fails with
/// anything other than a parse or syntax-depth error.
fn extract_committed_blob(
    repo_root: &Path,
    repository_id: &str,
    commit: &GitCommit,
    path: &str,
) -> Result<(BlobExtraction, crate::languages::cross_file::FileFacts)> {
    let skipped = |class| Ok((class, crate::languages::cross_file::FileFacts::default()));
    let bytes = git_blob_bytes(repo_root, &commit.sha, path)?;
    let Ok(source) = std::str::from_utf8(&bytes) else {
        return skipped(BlobExtraction::NonUtf8);
    };
    let source_file = SourceFile {
        path: repo_root.join(path),
        repo_relative_path: path.to_owned(),
    };
    // A wholly unparseable blob (the extractor's parse root is not the
    // language's file root — e.g. a committed starter template) is skipped
    // with the same deterministic diagnostic class as a non-UTF-8 blob,
    // never an abort of the whole replay.
    match scan_source_text_records(&source_file, source, repository_id) {
        Ok((records, facts)) => Ok((BlobExtraction::Extracted(records), facts)),
        Err(CodegraphError::Parse { .. }) => skipped(BlobExtraction::Unparseable),
        Err(CodegraphError::SyntaxTooDeep { .. }) => skipped(BlobExtraction::SyntaxTooDeep),
        Err(CodegraphError::NameTooLong { .. }) => skipped(BlobExtraction::NameTooLong),
        Err(error) => Err(error),
    }
}

/// Pushes the deterministic `Diagnostic` for a non-UTF-8 committed blob:
/// the blob is skipped, not aborted, and the diagnostic names the commit +
/// path with a fixed summary — never raw bytes (issue #438). `git show`
/// reads objects only, never mutating the checkout.
fn replay_non_utf8_diagnostic(
    repository_id: &str,
    commit: &GitCommit,
    path: &str,
    graph: &mut Graph,
) {
    replay_skip_diagnostic(
        repository_id,
        commit,
        path,
        graph,
        "non_utf8_source",
        "skipped source file: not valid UTF-8",
    );
}

/// Pushes the deterministic `Diagnostic` for a committed blob that cannot
/// be parsed at all (the extractor's parse root is not the language's file
/// root — e.g. a committed starter template carrying `{{placeholder}}`
/// tokens): the blob is skipped, not aborted, with the same fixed-summary
/// discipline as the non-UTF-8 class.
fn replay_unparseable_diagnostic(
    repository_id: &str,
    commit: &GitCommit,
    path: &str,
    graph: &mut Graph,
) {
    replay_skip_diagnostic(
        repository_id,
        commit,
        path,
        graph,
        "unparseable_source",
        "skipped source file: could not be parsed",
    );
}

/// Shared body of the replay skip diagnostics: the ID keys on the failure
/// class + repository + commit + path, the node's name is the class, and
/// the summary is a fixed string — never raw bytes.
fn replay_skip_diagnostic(
    repository_id: &str,
    commit: &GitCommit,
    path: &str,
    graph: &mut Graph,
    class: &str,
    summary: &str,
) {
    let diag_id = stable_id(&[
        "node",
        "diagnostic",
        class,
        repository_id,
        &commit.sha,
        path,
    ]);
    graph.push(
        GraphRecord::node(
            diag_id,
            NodeKind::Diagnostic,
            Some(path.to_owned()),
            None,
            Some(class.to_owned()),
            summary.to_owned(),
        )
        .with_temporal(commit.temporal()),
    );
}

/// Pushes this commit's tree-wide cross-file records (CALLS, IMPLEMENTS and
/// macro passes), stamped with the commit's temporal provenance. They are the
/// first records of the cross-file phase; [`replay_commit_cross_file_passes`]
/// runs the rest.
fn push_cross_file_records(
    repository_id: &str,
    commit: &GitCommit,
    facts_by_file: &BTreeMap<String, crate::languages::cross_file::FileFacts>,
    cross_file_memo: &mut Option<Vec<GraphRecord>>,
    calls: &mut crate::languages::cross_file::incremental::IncrementalCallResolver,
    graph: &mut Graph,
) {
    // Repo-wide cross-file call resolution for this commit's tree
    // (issue #152), stamped with the commit's temporal provenance like
    // every other syntax-backed record replayed at this commit.
    //
    // Repo-wide cross-file trait resolution (issue #344) for this commit's
    // tree: an out-of-line impl whose trait lives in another file
    // edge-backs here, stamped with the commit's temporal provenance.
    //
    // Repo-wide macro-invocation resolution (issue #148) for this commit's
    // tree: a `macro_invocation` naming the commit's unique repo-defined
    // macro edge-backs here; external/ambiguous names keep their
    // Diagnostics. Stamped with the commit's temporal provenance like the
    // CALLS/IMPLEMENTS passes above.
    //
    // All three read only `repository_id` and `facts_by_file`, so a commit
    // whose source tree equals the previous commit's reuses that output.
    let cross_file = cross_file_memo.get_or_insert_with(|| {
        // Call resolution carries per-file results from the previous commit
        // and re-resolves only files whose facts or index reads changed; its
        // records are exactly `cross_file_call_records` over this tree.
        calls.resolve(facts_by_file);
        let mut records = calls.call_records(repository_id, facts_by_file);
        records.extend(crate::languages::cross_file::cross_file_implements_records(
            repository_id,
            facts_by_file,
        ));
        records.extend(crate::languages::cross_file::cross_file_macro_records(
            repository_id,
            facts_by_file,
        ));
        // Held for the next commit: drop the growth slack from `extend`.
        records.shrink_to_fit();
        records
    });
    let temporal = Shared::from(commit.temporal());
    for record in cross_file.iter() {
        let mut record = record.clone();
        record.set_temporal(temporal.clone());
        graph.push(record);
    }
}

/// Runs the repo-wide cross-file passes over this commit's replayed tree and
/// the slice-scoped labeling passes, then applies owning-Cargo-package
/// attribution (issue #224).
///
/// The CALLS (issue #152), IMPLEMENTS (issue #344) and macro records come
/// first, from [`push_cross_file_records`]. The IMPORTS-target
/// (issue #444) pass here is stamped with the commit's temporal provenance
/// like every other syntax-backed record replayed at this commit. The
/// resolution-labeling (issue #134), test-scope (issue #223), and test-role
/// (issue #238) passes are scoped to `commit_records_start..` — they must
/// see only this commit's slice. Attribution (issue #117) is scoped wider,
/// to `commit_attribution_start..`, so it also covers this commit's
/// `Change` records. Slice-scoping is mandatory: an ADR-0004 symbol ID
/// carries no commit component, so a whole-graph pass would stamp every
/// historical version of a record with the LAST commit's manifest tree — a
/// fabricated fact at a pinned historical point.
#[allow(clippy::too_many_arguments)]
fn replay_commit_cross_file_passes(
    repository_id: &str,
    commit: &GitCommit,
    facts_by_file: &BTreeMap<String, crate::languages::cross_file::FileFacts>,
    calls: &crate::languages::cross_file::incremental::IncrementalCallResolver,
    attribution: &CrateAttributionIndex,
    commit_attribution_start: usize,
    commit_records_start: usize,
    graph: &mut Graph,
) {
    // Inbound IMPORTS edges to imported Module/File targets (issue #444)
    // for this commit's tree: each resolvable Rust `use` mints
    // `File —IMPORTS→ Module|File`, stamped with the commit's temporal
    // provenance like the CALLS/IMPLEMENTS passes above. `attribution` is
    // this commit's per-commit index, built above. Fail-closed:
    // unresolvable imports mint no edge.
    let import_target_edges: Vec<GraphRecord> =
        crate::languages::cross_file::cross_file_import_target_edges(
            repository_id,
            &graph.records()[commit_records_start..],
            facts_by_file,
            attribution,
        );
    for record in import_target_edges {
        graph.push(record.with_temporal(commit.temporal()));
    }
    // Same-file resolution labeling (issue #134) over this commit's slice,
    // from the resolution `push_cross_file_records` ran for this tree (or, when
    // it reused the previous commit's records, for the identical previous
    // tree): exactly `label_same_file_call_resolutions` over `facts_by_file`.
    calls.label_same_file(&mut graph.records_mut()[commit_records_start..]);
    // Out-of-line `#[cfg(test)] mod x;` test-scope marking (issue #223)
    // over this commit's replayed tree.
    crate::languages::cross_file::apply_out_of_line_test_scope(
        &mut graph.records_mut()[commit_records_start..],
        facts_by_file,
    );
    // Out-of-line `#[cfg(test)] mod x;` File-role stamping (issue #238),
    // slice-scoped to this commit like the pass above.
    crate::languages::cross_file::apply_out_of_line_test_roles(
        &mut graph.records_mut()[commit_records_start..],
        facts_by_file,
    );
    // Owning-Cargo-package attribution (issue #117), scoped to THIS
    // COMMIT'S SLICE (see the doc comment above for why).
    crate::crate_attribution::apply_crate_attribution(
        &mut graph.records_mut()[commit_attribution_start..],
        attribution,
    );
}

mod native;

/// Re-resolves this commit's DELETION `Change` records against the parent
/// tree where the file last existed (issue #117).
///
/// A DELETION's `Change` describes a path this commit no longer has, so the
/// per-commit attribution above resolved it against a tree the file is
/// absent from. If the commit also removed the enclosing `Cargo.toml` — a
/// whole-package removal — that walk reaches an OUTER manifest and claims
/// the file belonged to a package it never belonged to. Re-resolving
/// against the FIRST PARENT's tree makes a deletion cite the package that
/// lost it.
///
/// Costs one extra `ls-tree` only for commits that delete something; the
/// blob-OID parse memo is shared, so manifests already parsed at an
/// earlier commit are not re-parsed. A root commit deletes nothing.
///
/// A MERGE needs the reporting parent, not the mainline one: `diff-tree
/// -m` diffs against every parent and `--no-commit-id` discards which
/// produced each entry, so a file deleted on a side branch — one the
/// first parent never had — would be resolved against a tree with no
/// nested manifest and inherit an outer package. Each parent is asked
/// separately (only for merges; a single-parent commit reports all of
/// its deletions by definition and pays no extra call).
///
/// # Errors
///
/// Returns an error when a per-parent `diff-tree` or `ls-tree` Git command
/// fails.
fn replay_commit_deleted_paths(
    repo_root: &Path,
    commit: &GitCommit,
    deleted_paths: &BTreeSet<String>,
    commit_attribution_start: usize,
    commit_records_start: usize,
    manifest_outcome_memo: &mut BTreeMap<String, ManifestParseOutcome>,
    graph: &mut Graph,
) -> Result<()> {
    if deleted_paths.is_empty() {
        return Ok(());
    }
    let mut remaining = deleted_paths.clone();
    // A first-parent replay takes a merge's deletions from its first parent
    // alone (see `list_changes`), so that parent reports every one of them.
    let parents = if commit.first_parent {
        &commit.parents[..commit.parents.len().min(1)]
    } else {
        &commit.parents[..]
    };
    for parent_sha in parents {
        if remaining.is_empty() {
            break;
        }
        // Which of the remaining deletions THIS parent reports. A
        // single-parent commit reports all of them by definition, so it
        // pays no extra Git call; only a merge needs asking, because
        // `diff-tree -m` discards which parent produced each entry and
        // a file deleted on one branch may not exist on the other at
        // all. First parent wins an overlap, deterministically.
        let mine: BTreeSet<String> = if parents.len() == 1 {
            remaining.clone()
        } else {
            let reported = deletions_against_parent(repo_root, parent_sha, &commit.sha)?;
            remaining.intersection(&reported).cloned().collect()
        };
        if mine.is_empty() {
            continue;
        }
        let parent_tree = list_commit_tree(repo_root, parent_sha)?;
        let parent_attribution = commit_crate_attribution_index(
            repo_root,
            parent_sha,
            &parent_tree.manifests,
            &mut *manifest_outcome_memo,
        );
        crate::crate_attribution::apply_crate_attribution_where(
            &mut graph.records_mut()[commit_attribution_start..commit_records_start],
            &parent_attribution,
            |record| {
                matches!(
                    record,
                    GraphRecord::Node {
                        kind: NodeKind::Change,
                        repo_relative_path: Some(path),
                        ..
                    } if mine.contains(path)
                )
            },
        );
        remaining.retain(|path| !mine.contains(path));
    }
    // A deletion no parent reports (only reachable if Git's `-m` output
    // and the per-parent diffs disagree) keeps the post-commit answer
    // rather than being resolved against an arbitrary tree.
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn scan_repository_history_inner(
    repo_path: impl AsRef<Path>,
    repo_id_override: Option<&str>,
    window: &HistoryWindow,
) -> Result<Graph> {
    let mut graph = Graph::new();
    let transaction_time =
        replay_history_batches(repo_path.as_ref(), repo_id_override, window, &mut |batch| {
            graph.append(batch.into_graph());
            Ok(())
        })?;
    let producer = history_producer(&crate::languages_in_graph(&graph), &transaction_time);
    Ok(graph.stamp_producer(&producer))
}

/// One unit of replay output handed to a [`replay_history_batches`] sink.
pub(crate) enum ReplayBatch {
    /// Records that belong to no single commit: the `Repository` stamp, the
    /// `HistoryReplayWindow` node, and the history-replay tip.
    Repository(Graph),
    /// Every record replayed at one commit, carrying that commit's temporal
    /// metadata (issue #519: the unit of partitioned work).
    Commit {
        /// The commit's temporal metadata, as stamped on its records.
        temporal: crate::ir::TemporalMetadata,
        /// The commit's records.
        graph: Graph,
    },
    /// One commit replayed by the unit-cached replay (ADR 0014): already
    /// redacted and delta-encoded.
    Encoded(native::EncodedCommit),
}

impl ReplayBatch {
    fn into_graph(self) -> Graph {
        match self {
            Self::Repository(graph) | Self::Commit { graph, .. } => graph,
            Self::Encoded(encoded) => {
                let mut records = encoded.own;
                records.extend(encoded.foreign);
                Graph::from_records(records)
            }
        }
    }
}

/// How [`write_repository_history_jsonl_with_mode`] replays each commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayMode {
    /// Rebuild only what changed since the previous commit (ADR 0014). The
    /// default; writes exactly what [`ReplayMode::Full`] writes.
    UnitCached,
    /// Rebuild, redact and delta-encode the whole tree at every commit (the
    /// reference pipeline).
    Full,
}

/// Drives a history replay, handing each batch to `sink` as soon as it is
/// complete instead of accumulating the whole history in memory (issue #519).
///
/// Batches arrive in replay order: one [`ReplayBatch::Repository`] header
/// (Repository stamp + optional window node), one [`ReplayBatch::Commit`] per
/// replayed commit, then (full replays only) a second `Repository` batch
/// carrying the tip. Records are NOT yet producer-stamped: the producer names
/// every language seen across the whole replay, so it is only known once the
/// last batch is out. Returns the replay's transaction time.
fn replay_history_batches(
    repo_root: &Path,
    repo_id_override: Option<&str>,
    window: &HistoryWindow,
    sink: &mut dyn FnMut(ReplayBatch) -> Result<()>,
) -> Result<String> {
    replay_history_batches_with(
        repo_root,
        repo_id_override,
        window,
        HistoryWalk::Topo,
        None,
        sink,
    )
}

/// [`replay_history_batches`], replaying commits through the unit-cached
/// replay (yielding [`ReplayBatch::Encoded`]) when `cached_raw_literals` is
/// given; its value is the replay's `raw_literals` (redaction off).
#[allow(clippy::too_many_lines)]
fn replay_history_batches_with(
    repo_root: &Path,
    repo_id_override: Option<&str>,
    window: &HistoryWindow,
    walk: HistoryWalk,
    cached_raw_literals: Option<bool>,
    sink: &mut dyn FnMut(ReplayBatch) -> Result<()>,
) -> Result<String> {
    std::sync::LazyLock::force(&PROCESS_STARTED_AT);
    validate_repository(repo_root)?;

    let repo_identity = identity::compute_repository_identity(repo_root, repo_id_override);
    let (repository_id, repository) = repository_record_from_identity(&repo_identity);

    // The Repository node's per-run stamps (source snapshot at HEAD, inferred
    // valid time) are re-derived identically by a resumed replay, so the merged
    // record set converges byte-for-byte with a fresh full replay (issue #224).
    let stamp = repository_stamp(repo_root, &repository_id, repository)?;
    let transaction_time = stamp.transaction_time.clone();
    let mut graph = Graph::new();
    graph.push(stamp.node);

    // Issue #256: resolve the commit window before walking any history. The
    // full-history default resolves through the exact pre-#256 `rev-list`
    // invocation and records no window node; every windowed form records one
    // `HistoryReplayWindow` node, `CONTAINS`-attached to the Repository, so a
    // bounded store is never mistaken for full history.
    let resolved = resolve_window(repo_root, window, walk)?;
    if let Some(payload) = resolved.payload {
        let (node, edge) =
            history_replay_window_records(&repository_id, payload, &transaction_time);
        graph.push(node);
        graph.push(edge);
    }

    // Replay memos (see `ReplayMemo`): a `Cargo.toml` is typically unchanged
    // across hundreds of commits, so each distinct manifest blob is parsed once
    // for the whole replay (issue #117); a source blob unchanged at its path
    // since the previous commit reuses that commit's extraction.
    // A windowed replay cuts history at its oldest commit; only parent links
    // between two replayed commits can be represented (see
    // `replay_commit_node`). A full replay keeps every parent link.
    // A first-parent walk cuts every side branch the same way (issue #651).
    let replayed_shas: Option<BTreeSet<String>> = (!matches!(window, HistoryWindow::Full)
        || walk.is_first_parent())
    .then(|| resolved.commits.iter().map(|c| c.sha.clone()).collect());
    let mut memo = ReplayMemo::default();
    sink(ReplayBatch::Repository(std::mem::take(&mut graph)))?;
    // Issue #519: each commit replays into its own graph and is handed off
    // before the next one starts, so peak memory tracks one commit's tree,
    // never the whole history. Every slice-scoped pass inside
    // `replay_commit` already keys off the commit's own slice, so a fresh
    // per-commit graph is exactly the slice it always operated on.
    // Each commit's graph is sized by the previous commit's: consecutive trees
    // are nearly the same size, and growing by doubling would copy every
    // (multi-kilobyte, inline) record several times over.
    let mut capacity_hint = 0usize;
    let mut native = cached_raw_literals
        .map(|raw_literals| native::NativeReplay::new(&repository_id, raw_literals));
    for commit in &resolved.commits {
        if let Some(native) = native.as_mut() {
            let encoded =
                native.replay_commit(repo_root, commit, replayed_shas.as_ref(), &mut memo)?;
            sink(ReplayBatch::Encoded(encoded))?;
            continue;
        }
        let mut commit_graph = Graph::with_capacity(capacity_hint + capacity_hint / 16);
        replay_commit(
            repo_root,
            &repository_id,
            commit,
            replayed_shas.as_ref(),
            &mut memo,
            &mut commit_graph,
        )?;
        capacity_hint = commit_graph.records().len();
        sink(ReplayBatch::Commit {
            temporal: commit.temporal(),
            graph: commit_graph,
        })?;
    }

    // Issue #224: a full, unwindowed history replay ends at a named frontier
    // so the next replay can start from the new commits instead of replaying
    // everything. The tip node records the newest covered commit; windowed
    // replays deliberately record NO tip — a bounded store is not a valid
    // resume frontier (resuming from one would silently drop the
    // bounded-out history).
    if matches!(window, HistoryWindow::Full)
        && let Some(tip_commit) = resolved.commits.last()
    {
        let (tip_node, tip_edge) = history_replay_tip_records(
            &repository_id,
            tip_commit,
            resolved.commits.len(),
            walk,
            &transaction_time,
        );
        graph.push(tip_node);
        graph.push(tip_edge);
    }
    sink(ReplayBatch::Repository(graph))?;
    Ok(transaction_time)
}

#[derive(Debug, Clone)]
struct GitCommit {
    sha: String,
    parents: Vec<String>,
    committed_at: String,
    authored_at: String,
    author_name: String,
    author_email: String,
    subject: String,
    /// The replay walks the first-parent chain (issue #651): a merge's
    /// changes and deletions are against its first parent only.
    first_parent: bool,
}

impl GitCommit {
    fn temporal(&self) -> TemporalMetadata {
        TemporalMetadata {
            git_commit: self.sha.clone(),
            git_parent_commits: self.parents.clone(),
            valid_time: self.committed_at.clone(),
            author_time: Some(self.authored_at.clone()),
            observed_at: self.committed_at.clone(),
            valid_time_source: Some("git_commit_committer_date".to_owned()),
        }
    }

    fn short_sha(&self) -> &str {
        short_sha(&self.sha)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct GitChange {
    status: String,
    path: String,
}

fn list_commits(repo_root: &Path, walk: HistoryWalk) -> Result<Vec<GitCommit>> {
    let mut args = vec!["rev-list", "--reverse", "--topo-order"];
    args.extend(walk.rev_list_flag());
    args.push("HEAD");
    let output = git_output(repo_root, &args)?;
    let mut commits = output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|sha| commit_metadata(repo_root, sha.trim()))
        .collect::<Result<Vec<GitCommit>>>()?;
    walk.mark(&mut commits);
    Ok(commits)
}

fn commit_metadata(repo_root: &Path, sha: &str) -> Result<GitCommit> {
    let output = git_output(
        repo_root,
        &["show", "-s", "--format=%H%n%P%n%cI%n%aI%n%an%n%ae%n%s", sha],
    )?;
    let mut lines = output.lines();
    let full_sha = required_line(&mut lines, "commit sha")?;
    let parents = required_line(&mut lines, "commit parents")?;
    let committed_at = required_line(&mut lines, "commit time")?;
    let authored_at = required_line(&mut lines, "author time")?;
    let author_name = required_line(&mut lines, "author name")?;
    let author_email = required_line(&mut lines, "author email")?;
    let subject = lines.collect::<Vec<_>>().join("\n");

    Ok(GitCommit {
        sha: full_sha.to_owned(),
        parents: parents
            .split_whitespace()
            .filter(|parent| !parent.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        committed_at: normalize_timestamp(committed_at),
        authored_at: normalize_timestamp(authored_at),
        author_name: author_name.to_owned(),
        author_email: author_email.to_owned(),
        subject,
        first_parent: false,
    })
}

/// Normalizes ISO 8601 timestamps to use `Z` suffix for UTC.
fn normalize_timestamp(ts: &str) -> String {
    ts.strip_suffix("+00:00")
        .map_or_else(|| ts.to_owned(), |s| format!("{s}Z"))
}

/// Lists the paths one commit changed, NUL-delimited.
///
/// `-z` must match [`list_commit_tree`]: the two listings are separate Git
/// commands whose paths are joined by `CHANGED_IN` edges, so if only one reads
/// unquoted output a path containing `"`, a tab, or a non-ASCII byte is spelled
/// one way on the `File` node and another on the `Change` node — the file is
/// indexed but silently orphaned from every history lane. Output is read as
/// BYTES and decoded per token so an undecodable path is skipped, never fatal.
///
/// `--name-status -z` emits `status NUL path NUL`, except for rename/copy
/// statuses (`R###` / `C###`), which emit `status NUL source NUL destination
/// NUL`. The destination is the changed path.
fn list_changes(repo_root: &Path, commit: &GitCommit) -> Result<Vec<GitChange>> {
    // A first-parent replay records what a merge brought into the trunk:
    // its diff against the first parent. `-m` would add its diff against
    // each other parent, which is everything the trunk gained since the
    // branch forked (issue #651).
    if commit.first_parent
        && commit.parents.len() > 1
        && let Some(first) = commit.parents.first()
    {
        let output = git_output_bytes(
            repo_root,
            &[
                "diff-tree",
                "--no-commit-id",
                "--name-status",
                "-r",
                "-z",
                first,
                &commit.sha,
            ],
        )?;
        return Ok(parse_name_status_z(&output));
    }
    let output = git_output_bytes(
        repo_root,
        &[
            "diff-tree",
            "-m",
            "--no-commit-id",
            "--name-status",
            "-r",
            "-z",
            "--root",
            &commit.sha,
        ],
    )?;
    Ok(parse_name_status_z(&output))
}

/// The paths one PARENT reports as deleted by `commit` (issue #117).
///
/// `diff-tree -m --no-commit-id` diffs a merge against every parent and
/// discards which one produced a given entry, so a deletion can only be
/// attributed to the tree it actually came from by asking each parent
/// separately. Used ONLY to route merge deletions to the right parent tree;
/// which `Change` records exist is still decided by [`list_changes`].
fn deletions_against_parent(
    repo_root: &Path,
    parent_sha: &str,
    commit_sha: &str,
) -> Result<BTreeSet<String>> {
    let output = git_output_bytes(
        repo_root,
        &[
            "diff-tree",
            "--no-commit-id",
            "--name-status",
            "-r",
            "-z",
            parent_sha,
            commit_sha,
        ],
    )?;
    Ok(parse_name_status_z(&output)
        .into_iter()
        .filter(|change| change.status.starts_with('D'))
        .map(|change| change.path)
        .collect())
}

/// Parses `--name-status -z` output into de-duplicated changes.
fn parse_name_status_z(output: &[u8]) -> Vec<GitChange> {
    let mut tokens = output
        .split(|byte| *byte == 0)
        .map(|raw| std::str::from_utf8(raw).ok())
        .filter(|token| token.is_none_or(|token| !token.is_empty()));

    let mut seen = BTreeSet::new();
    let mut changes = Vec::new();
    while let Some(status) = tokens.next() {
        // A status token is always ASCII; an undecodable one means the stream
        // is not where we think it is, so stop rather than mis-pair fields.
        let Some(status) = status else { break };
        // Rename and copy carry a source path before the destination.
        let renamed = status.starts_with('R') || status.starts_with('C');
        let first = tokens.next();
        let path = if renamed { tokens.next() } else { first };
        let Some(path) = path else { continue };
        // An undecodable path is skipped; its status token was consumed above,
        // so the stream stays aligned.
        let Some(path) = path else { continue };
        if status.is_empty() || path.is_empty() {
            continue;
        }
        let change = GitChange {
            status: status.to_owned(),
            path: normalize_git_path(path),
        };
        if seen.insert(change.clone()) {
            changes.push(change);
        }
    }
    changes
}

/// One commit tree's indexed source files and Cargo manifests, from a SINGLE
/// `git ls-tree` invocation (issue #117).
#[derive(Debug, Default)]
struct CommitTree {
    /// `(repo-relative source path, blob OID)` for every indexed source,
    /// sorted by path — the same path set the pre-#117
    /// `list_indexed_source_files` produced. The OID keys the
    /// [`ReplayMemo`] source extractions.
    sources: Vec<(String, String)>,
    /// `(repo-relative manifest path, blob OID)` for every `Cargo.toml`,
    /// sorted by path. The OID lets the replay parse each distinct manifest
    /// blob once instead of once per commit.
    manifests: Vec<(String, String)>,
}

/// Lists a commit's indexed sources and Cargo manifests in one `ls-tree` pass.
///
/// Uses the full (non-`--name-only`) form so each entry carries its object TYPE
/// and OID: the type filter drops submodule gitlinks — which are `commit`
/// entries, not readable blobs — and the OID keys the manifest parse memo.
///
/// `-z` is load-bearing, not a style choice. Git C-quotes any path containing a
/// non-ASCII byte, `"`, `\`, or a control character — wrapping it in literal
/// quotes that no subsequent `git show <sha>:<path>` can resolve. (Setting
/// `core.quotePath=false` suppresses only the NON-ASCII half, so it is not a
/// sufficient fix.) The working-tree walk reads `git ls-files -z`, whose
/// NUL-delimited output is never quoted, so without `-z` here a quote-bearing
/// path is indexed by `eg scan` and silently ABSENT from `eg scan-history`.
///
/// Output is read as BYTES and decoded per entry: a Git path is a byte string
/// and need not be UTF-8, so one undecodable path is skipped — mirroring the
/// issue-#438 undecodable-blob skip — rather than aborting the whole replay.
///
/// Both filters prune any path with a `target` component, mirroring
/// [`is_indexed_source`], so committed build output never contributes sources
/// or owning packages.
fn list_commit_tree(repo_root: &Path, sha: &str) -> Result<CommitTree> {
    let output = git_output_bytes(repo_root, &["ls-tree", "-r", "-z", sha])?;
    let mut tree = CommitTree::default();
    for raw in output.split(|byte| *byte == 0) {
        let Ok(entry) = std::str::from_utf8(raw) else {
            // A path whose bytes are not UTF-8: skip this entry, keep replaying.
            continue;
        };
        // `<mode> SP <type> SP <object> TAB <path>`
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        let mut fields = meta.split_whitespace();
        let (Some(mode), Some(object_type), Some(oid)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if object_type != "blob" {
            // A `commit` entry is a submodule gitlink: its content belongs to a
            // different repository and cannot be read from this one.
            continue;
        }
        // A symlink IS a blob (mode 120000) whose content is the link target,
        // not the file's. Reading one as manifest text would parse
        // `../real/Cargo.toml` as TOML and report `unparseable_manifest` about a
        // manifest that is perfectly valid. The working-tree walk excludes
        // symlinks through `symlink_metadata(..).is_file()`; match it, so both
        // discovery paths agree that a symlinked manifest is invisible.
        if mode == "120000" {
            continue;
        }
        // Only the metadata prefix is split off; the path is taken verbatim,
        // since a NUL-delimited entry carries no trailing newline and a path
        // may legitimately begin or end with whitespace.
        let path = normalize_git_path(path);
        // The operator scan scope (`[scan] include`/`exclude`) prunes the
        // replayed tree exactly as it prunes working-tree discovery.
        if !crate::scan_scope::current().admits(&path) {
            crate::scan_scope::record_exclusion();
            continue;
        }
        let as_path = Path::new(path.as_str());
        if is_indexed_source(as_path) {
            tree.sources.push((path, oid.to_owned()));
            continue;
        }
        if is_cargo_manifest_path(as_path) {
            tree.manifests.push((path, oid.to_owned()));
        }
    }
    tree.sources.sort();
    tree.manifests.sort();
    Ok(tree)
}

/// Matches the working-tree scanner's manifest set (`fs::discover_cargo_manifests`):
/// the basename must be exactly `Cargo.toml` (case-sensitive), and the path must
/// not sit under a `target/` build directory.
fn is_cargo_manifest_path(path: &Path) -> bool {
    path.file_name().and_then(std::ffi::OsStr::to_str) == Some("Cargo.toml")
        && !path.components().any(|c| c.as_os_str() == "target")
}

/// Builds the crate-attribution index for one commit's tree (issue #117).
///
/// Reads each manifest blob through the same read-only `git show` plumbing the
/// source replay uses, and reduces it with `manifest_deps::manifest_package_outcome`
/// — the SAME reduction the working-tree harvest calls, so the two paths cannot
/// disagree about what a manifest declares.
///
/// `memo` caches the reduction by blob OID across the whole replay: a manifest
/// is typically unchanged for hundreds of commits, so this parses each distinct
/// manifest blob exactly once.
///
/// A blob that cannot be read or decoded becomes an `Unreadable` fact, never an
/// aborted replay — mirroring the non-UTF-8 source skip (issue #438).
fn commit_crate_attribution_index(
    repo_root: &Path,
    sha: &str,
    manifests: &[(String, String)],
    memo: &mut BTreeMap<String, ManifestParseOutcome>,
) -> CrateAttributionIndex {
    let mut facts = Vec::with_capacity(manifests.len());
    for (path, oid) in manifests {
        let outcome = memo.get(oid).cloned().unwrap_or_else(|| {
            let outcome = git_blob_bytes(repo_root, sha, path)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .map_or(ManifestParseOutcome::Unreadable, |text| {
                    crate::manifest_deps::manifest_package_outcome(&text)
                });
            memo.insert(oid.clone(), outcome.clone());
            outcome
        });
        facts.push(ManifestPackageFact::new(path.clone(), outcome));
    }
    CrateAttributionIndex::from_facts(facts)
}

/// Matches the live scanner's source set (`fs::discover_source_files`) so the history
/// replay indexes exactly what `eg scan` would, keeping it consistent with the
/// freshness dirty probe (which is scoped the same way):
/// - a **case-sensitive** lowercase supported extension (`.rs`, `.py`, `.ts`, `.tsx`,
///   `.go`) — the scanner matches `extension()` exactly, so an uppercase `LIB.RS` is
///   not a source (GGG1);
/// - never under a `target/` build directory, which `fs::should_descend` prunes,
///   so committed build output is not indexed (GGG2).
fn is_indexed_source(path: &Path) -> bool {
    crate::languages::is_supported_source(path)
        && !path.components().any(|c| c.as_os_str() == "target")
}

/// Reads a committed blob's RAW bytes via `git show <sha>:<path>` (issue #438).
///
/// Returns the bytes undecoded so the caller can decode-or-skip a non-UTF-8
/// blob rather than aborting the whole replay (the shared `git_output` decodes
/// via `String::from_utf8` and would error). `git show` reads Git objects only
/// and never mutates the working tree.
fn git_blob_bytes(repo_root: &Path, sha: &str, path: &str) -> Result<Vec<u8>> {
    git_output_bytes(repo_root, &["show", &format!("{sha}:{path}")])
}

fn commit_record(repository_id: &str, commit: &GitCommit) -> GraphRecord {
    let id = stable_id(&["node", "commit", repository_id, &commit.sha]);
    GraphRecord::node(
        id,
        NodeKind::Commit,
        None,
        None,
        Some(commit.sha.clone()),
        format!(
            "Git commit {} at {}: {}",
            commit.short_sha(),
            commit.committed_at,
            commit.subject
        ),
    )
    .with_temporal(commit.temporal())
    .with_author(
        Some(commit.author_name.clone()),
        Some(commit.author_email.clone()),
    )
}

fn change_record(repository_id: &str, commit: &GitCommit, change: &GitChange) -> GraphRecord {
    let id = stable_id(&[
        "node",
        "change",
        repository_id,
        &commit.sha,
        &change.status,
        &change.path,
    ]);
    GraphRecord::node(
        id,
        NodeKind::Change,
        Some(change.path.clone()),
        None,
        Some(format!("{} {}", change.status, change.path)),
        format!(
            "Git change {} to {} in commit {}",
            change.status,
            change.path,
            commit.short_sha()
        ),
    )
    .with_temporal(commit.temporal())
}

/// Gates ONLY the two `CHANGED_IN` edges (to the commit and to the change) —
/// which are minted for `File`/`Symbol` nodes in a changed path. It does NOT gate
/// temporal-history membership: every record (Module, Import, etc.) is stamped
/// with `commit.temporal()` and `graph.push`-ed at every commit via the `else`
/// arm of the caller, so Module/Import body drift stays content-comparable in
/// scan-history (issue #206; end-to-end regression:
/// `scan_history_detects_inline_module_body_drift_end_to_end`).
const fn is_temporal_change_target(record: &GraphRecord) -> bool {
    matches!(
        record,
        GraphRecord::Node {
            kind: NodeKind::File | NodeKind::Symbol,
            ..
        }
    )
}

fn git_output(repo_root: &Path, args: &[&str]) -> Result<String> {
    let output = crate::git_command::git()
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|source| CodegraphError::GitCommand {
            command: command_display(repo_root, args),
            message: source.to_string(),
        })?;

    if !output.status.success() {
        return Err(CodegraphError::GitCommand {
            command: command_display(repo_root, args),
            message: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }

    String::from_utf8(output.stdout).map_err(|source| CodegraphError::GitCommand {
        command: command_display(repo_root, args),
        message: source.to_string(),
    })
}

/// Runs a git command and returns its RAW stdout bytes (issue #438).
///
/// The bytes-returning sibling of [`git_output`]: it applies the same failure
/// handling (a non-zero exit is an error) but never decodes stdout as UTF-8, so
/// a non-UTF-8 blob reaches the caller intact instead of aborting. Used only by
/// `git_blob_bytes`; the shared `git_output` is deliberately left unchanged.
fn git_output_bytes(repo_root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = crate::git_command::git()
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|source| CodegraphError::GitCommand {
            command: command_display(repo_root, args),
            message: source.to_string(),
        })?;

    if !output.status.success() {
        return Err(CodegraphError::GitCommand {
            command: command_display(repo_root, args),
            message: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }

    Ok(output.stdout)
}

fn command_display(repo_root: &Path, args: &[&str]) -> String {
    let mut parts = vec![
        "git".to_owned(),
        "-C".to_owned(),
        repo_root.display().to_string(),
    ];
    parts.extend(args.iter().map(|arg| (*arg).to_owned()));
    parts.join(" ")
}

fn required_line<'a>(
    lines: &mut impl Iterator<Item = &'a str>,
    field_name: &str,
) -> Result<&'a str> {
    lines.next().ok_or_else(|| CodegraphError::GitCommand {
        command: "git show -s --format=%H%n%P%n%cI%n%aI%n%an%n%ae%n%s".to_owned(),
        message: format!("missing {field_name}"),
    })
}

fn normalize_git_path(path: &str) -> String {
    path.split('/')
        .filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .collect::<Vec<_>>()
        .join("/")
}

fn short_sha(sha: &str) -> &str {
    if sha.len() >= 12 { &sha[..12] } else { sha }
}

#[cfg(test)]
mod history_window_tests {
    use super::*;
    use crate::error::CodegraphError;

    /// Records spanning every `GraphRecord` variant, with the flattened
    /// user-context fields, temporal metadata, escapes and a stale producer.
    fn producer_splice_records() -> Vec<GraphRecord> {
        let temporal = r#""temporal":{"git_commit":"0856f39","git_parent_commits":["9c49a25"],"valid_time":"2026-11-22T12:14:05-05:00","author_time":"2026-11-22T12:13:58-05:00","observed_at":"2026-11-22T12:14:05-05:00","valid_time_source":"git_commit_committer_date"}"#;
        let stale = r#""producer":{"egregore_version":"0.0.1","producer_kind":"scan","producer_components":{},"producer_started_at":"2020-01-01T00:00:00Z"}"#;
        [
            format!(
                r#"{{"record_type":"node","id":"codegraph:v11:n","kind":"Symbol","schema_version":11,"repo_relative_path":"src/a.rs","span":{{"start_byte":1,"end_byte":9,"start_line":1,"end_line":2,"start_column":0,"end_column":1}},"name":"a::B","language":"rust","signature":"struct B","doc":"quote \" brace }} tab \t unicode é","proposed_rule_text":"rule","scope":{{"repo":"r","language":"rust"}},{temporal},"summary":"Rust struct a::B"}}"#
            ),
            format!(
                r#"{{"record_type":"node","id":"codegraph:v11:m","kind":"File","schema_version":11,"summary":"file }}",{stale}}}"#
            ),
            format!(
                r#"{{"record_type":"edge","id":"codegraph:v11:e","schema_version":11,"label":"CALLS","source":"codegraph:v11:n","target":"codegraph:v11:m","resolution":"ambiguous",{temporal},"summary":"a calls b"}}"#
            ),
            format!(
                r#"{{"record_type":"tombstone","id":"codegraph:v11:t","schema_version":11,"deleted_id":"codegraph:v11:n","summary":"gone",{stale}}}"#
            ),
        ]
        .iter()
        .map(|json| serde_json::from_str(json).expect("fixture record parses"))
        .collect()
    }

    #[test]
    fn append_producer_json_matches_serializing_the_stamped_record() {
        let producer = history_producer(
            &[crate::languages::Language::Rust],
            "2026-11-24T09:57:01-05:00",
        );
        let producer_json = serde_json::to_string(&producer).expect("producer json");
        for record in producer_splice_records() {
            let expected = serde_json::to_string(&record.clone().with_producer(producer.clone()))
                .expect("stamped json");
            let mut unstamped = record;
            clear_producer(&mut unstamped);
            let line = serde_json::to_string(&unstamped).expect("unstamped json");
            assert_eq!(
                append_producer_json(&line, &producer_json).as_deref(),
                Some(expected.as_str()),
                "splice must equal serde for {line}"
            );
        }
    }

    #[test]
    fn append_producer_json_rejects_non_objects() {
        assert_eq!(append_producer_json("", "{}"), None);
        assert_eq!(append_producer_json("}", "{}"), None);
        assert_eq!(append_producer_json("{}", "{}"), None);
        assert_eq!(append_producer_json("[1]", "{}"), None);
        assert_eq!(append_producer_json("x}", "{}"), None);
    }

    fn window_code(error: CodegraphError) -> &'static str {
        match error {
            CodegraphError::HistoryWindow { code, .. } => code,
            other => panic!("expected a HistoryWindow error, got: {other:?}"),
        }
    }

    #[test]
    fn no_flags_selects_full_history() {
        assert_eq!(
            HistoryWindow::from_flags(None, None, None, None).expect("no flags are valid"),
            HistoryWindow::Full
        );
    }

    #[test]
    fn max_commits_parses_positive_counts() {
        assert_eq!(
            HistoryWindow::from_flags(Some("3"), None, None, None).expect("valid count"),
            HistoryWindow::Count { max_commits: 3 }
        );
    }

    #[test]
    fn max_commits_rejects_zero() {
        assert_eq!(
            window_code(
                HistoryWindow::from_flags(Some("0"), None, None, None)
                    .expect_err("zero commits is an empty window")
            ),
            "invalid_window"
        );
    }

    #[test]
    fn max_commits_rejects_non_integers() {
        for raw in ["many", "-2", "3.5", ""] {
            assert_eq!(
                window_code(
                    HistoryWindow::from_flags(Some(raw), None, None, None)
                        .expect_err("non-integer count must be rejected")
                ),
                "invalid_window",
                "input {raw:?} should be an invalid_window"
            );
        }
    }

    #[test]
    fn since_accepts_rfc3339_and_normalizes_to_utc() {
        assert_eq!(
            HistoryWindow::from_flags(None, Some("2026-01-04T00:00:00Z"), None, None)
                .expect("valid instant"),
            HistoryWindow::Since {
                instant: "2026-01-04T00:00:00Z".to_owned()
            }
        );
        assert_eq!(
            HistoryWindow::from_flags(None, Some("2026-01-04T02:00:00+02:00"), None, None)
                .expect("offset instant is valid RFC 3339"),
            HistoryWindow::Since {
                instant: "2026-01-04T00:00:00Z".to_owned()
            }
        );
    }

    #[test]
    fn since_rejects_non_rfc3339() {
        for raw in ["tomorrow", "2026-01-04", "2026-13-99T99:99:99Z", ""] {
            assert_eq!(
                window_code(
                    HistoryWindow::from_flags(None, Some(raw), None, None)
                        .expect_err("non-RFC-3339 instant must be rejected")
                ),
                "invalid_window",
                "input {raw:?} should be an invalid_window"
            );
        }
    }

    #[test]
    fn range_accepts_from_and_to_forms() {
        assert_eq!(
            HistoryWindow::from_flags(None, None, Some("v1.0".to_owned()), Some("main".to_owned()))
                .expect("from+to is a valid range"),
            HistoryWindow::Range {
                from: Some("v1.0".to_owned()),
                to: Some("main".to_owned())
            }
        );
        assert_eq!(
            HistoryWindow::from_flags(None, None, Some("v1.0".to_owned()), None)
                .expect("lone from is a valid range"),
            HistoryWindow::Range {
                from: Some("v1.0".to_owned()),
                to: None
            }
        );
        assert_eq!(
            HistoryWindow::from_flags(None, None, None, Some("main".to_owned()))
                .expect("lone to is a valid range"),
            HistoryWindow::Range {
                from: None,
                to: Some("main".to_owned())
            }
        );
    }

    #[test]
    fn conflicting_window_forms_are_rejected() {
        assert_eq!(
            window_code(
                HistoryWindow::from_flags(Some("3"), Some("2026-01-04T00:00:00Z"), None, None)
                    .expect_err("count and since conflict")
            ),
            "conflicting_window"
        );
        assert_eq!(
            window_code(
                HistoryWindow::from_flags(Some("3"), None, Some("v1.0".to_owned()), None)
                    .expect_err("count and from conflict")
            ),
            "conflicting_window"
        );
        assert_eq!(
            window_code(
                HistoryWindow::from_flags(
                    None,
                    Some("2026-01-04T00:00:00Z"),
                    None,
                    Some("main".to_owned())
                )
                .expect_err("since and to conflict")
            ),
            "conflicting_window"
        );
    }
}

#[cfg(test)]
mod replay_memo_facts_tests {
    use super::*;

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let output = crate::git_command::git()
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8(output.stdout)
            .expect("utf-8")
            .trim()
            .to_owned()
    }

    /// A path and its new contents, or `None` to delete it.
    type FileStep = (&'static str, Option<&'static [u8]>);

    fn commit_tree_state(root: &Path, files: &[FileStep]) -> GitCommit {
        for (path, contents) in files {
            let full = root.join(path);
            match contents {
                Some(bytes) => {
                    std::fs::create_dir_all(full.parent().expect("parent")).expect("mkdir");
                    std::fs::write(full, bytes).expect("write");
                }
                None => std::fs::remove_file(full).expect("remove"),
            }
        }
        git_in(root, &["add", "-A"]);
        git_in(root, &["commit", "-q", "--allow-empty", "-m", "step"]);
        GitCommit {
            sha: git_in(root, &["rev-parse", "HEAD"]),
            parents: Vec::new(),
            committed_at: "2026-01-01T00:00:00Z".to_owned(),
            authored_at: "2026-01-01T00:00:00Z".to_owned(),
            author_name: "t".to_owned(),
            author_email: "t@example.invalid".to_owned(),
            subject: "step".to_owned(),
            first_parent: false,
        }
    }

    /// The facts map the replay used to build at every commit: every tree
    /// source extracted from scratch, keeping the non-empty facts.
    fn fresh_facts(
        root: &Path,
        commit: &GitCommit,
        tree: &CommitTree,
    ) -> BTreeMap<String, crate::languages::cross_file::FileFacts> {
        tree.sources
            .iter()
            .filter_map(|(path, _)| {
                let (_, facts) =
                    extract_committed_blob(root, "repo", commit, path).expect("extract");
                (!facts.is_empty()).then(|| (path.clone(), facts))
            })
            .collect()
    }

    const A1: &[u8] = b"pub fn helper() -> u32 { 1 }\npub fn entry() -> u32 { helper() }\n";
    const A2: &[u8] = b"pub fn helper() -> u32 { 2 }\npub fn other() -> u32 { helper() }\n";
    const B: &[u8] = b"pub struct Thing;\nimpl Thing { pub fn make() -> Self { Thing } }\n";
    const C: &[u8] = b"pub fn c() -> u32 { crate::a::helper() }\n";
    const COMMENT_ONLY: &[u8] = b"// nothing to resolve here\n";
    const NON_UTF8: &[u8] = b"pub fn bad() {}\n// \xff\xfe\n";

    /// `ReplayMemo::facts` is maintained incrementally (only changed blobs
    /// touch it), and must equal the map a from-scratch extraction of every
    /// tree source gives, across modifies, deletes, adds, a blob that loses
    /// all its facts, a blob that stops being UTF-8, a revert to an earlier
    /// blob and a source-free commit.
    #[test]
    fn memo_facts_match_a_fresh_extraction_of_every_tree() {
        let repo = tempfile::tempdir().expect("tempdir");
        let root = repo.path();
        git_in(root, &["init", "-q"]);
        let steps: [&[FileStep]; 7] = [
            &[
                ("src/a.rs", Some(A1)),
                ("src/b.rs", Some(B)),
                ("src/bad.rs", Some(NON_UTF8)),
            ],
            &[("src/a.rs", Some(A2))],
            &[("src/b.rs", None), ("src/c.rs", Some(C))],
            &[
                ("src/a.rs", Some(COMMENT_ONLY)),
                ("src/c.rs", Some(NON_UTF8)),
            ],
            &[("README.md", Some(b"docs only\n".as_slice()))],
            &[("src/a.rs", Some(A1)), ("src/b.rs", Some(B))],
            &[("src/c.rs", Some(C)), ("src/bad.rs", None)],
        ];
        let mut memo = ReplayMemo::default();
        let mut sizes = Vec::new();
        for files in steps {
            let commit = commit_tree_state(root, files);
            let tree = list_commit_tree(root, &commit.sha).expect("ls-tree");
            advance_source_memo(root, "repo", &commit, &tree, &mut memo).expect("advance");
            let expected = fresh_facts(root, &commit, &tree);
            assert_eq!(memo.facts, expected, "memo facts at {}", commit.sha);
            sizes.push(expected.len());
        }
        // The fixture exercises both growth and shrinkage of the map.
        assert_eq!(sizes, vec![2, 2, 2, 0, 0, 2, 3]);
    }
}
