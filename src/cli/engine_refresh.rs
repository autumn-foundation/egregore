//! `eg refresh` of a new store (ADR `the-database-is-the-engine`, step 6).
//!
//! The extractor compares each file with the store itself, so there is no
//! cache and no frontier. The new commits go first, and then what the working
//! tree has besides them.

use anyhow::{Context, Result};
use serde::Serialize;

use super::cli_project_config;
use super::config::note_scan_scope;
use super::engine_write::open_store;
use super::freshness_cmd::store_exclusions_including_egregore;
use super::scan::{RefreshOptions, RefreshReport};
use crate::engine::extract::{Extractor, Repository};
use crate::engine::store::{Receipt, ValidTime};
use crate::freshness;
use crate::identity::{working_tree_has_edits, working_tree_snapshot_excluding};
use crate::ir::{SnapshotHead, SourceSnapshotPayload};

/// `--no-history` was passed.
const HISTORY_NOT_REQUESTED: &str = "not_requested";
/// `--watch` only: `HEAD` did not move since the last refresh, so this one did
/// not look at the history.
const HISTORY_HEAD_UNCHANGED: &str = "head_unchanged";
/// The directory has no Git history.
const HISTORY_NONE: &str = "no_history";
/// The store has the commit at `HEAD` already.
const HISTORY_CURRENT: &str = "current";
/// New commits were written.
const HISTORY_ADVANCED: &str = "advanced";
/// The store was empty, and got the history.
const HISTORY_BOOTSTRAPPED: &str = "bootstrapped";

/// What a refresh did with the Git history. Part of the `eg refresh` report.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct HistoryCatchUpReport {
    /// One of the `HISTORY_*` codes.
    pub(crate) status: &'static str,
    /// The commit that the history ends with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tip: Option<String>,
    /// The commits that were written.
    pub(crate) processed_commits: usize,
    /// The nodes and links that they changed.
    pub(crate) records_written: usize,
}

impl HistoryCatchUpReport {
    fn of(status: &'static str, tip: Option<&str>, commits: usize, records: usize) -> Self {
        Self {
            status,
            tip: tip.map(str::to_owned),
            processed_commits: commits,
            records_written: records,
        }
    }

    /// The report of a `--watch` refresh whose `HEAD` did not move.
    pub(super) fn head_unchanged() -> Self {
        Self::of(HISTORY_HEAD_UNCHANGED, None, 0, 0)
    }
}

/// Makes the store say what the repository says.
pub(super) fn refresh(options: &RefreshOptions) -> Result<RefreshReport> {
    let (root, data_dir) = (options.repo_path.as_path(), options.data_dir.as_path());
    let _scope_note = note_scan_scope();
    let config = cli_project_config();
    let config = config.as_ref().map(|loaded| &loaded.config);
    let raw = options.raw_literals
        || config
            .and_then(|config| config.redaction.raw_literals)
            .unwrap_or_default();
    anyhow::ensure!(
        !raw,
        "a store never keeps a secret in the source, so it takes no raw literals"
    );
    #[cfg(feature = "embeddings")]
    if options.embed {
        eprintln!("--embed has no effect here: a search by meaning makes its own vectors");
    }
    let name = config.and_then(|config| config.repo_id_override.as_deref());
    let name = options.repo_id_override.as_deref().or(name);
    let repository = Repository::of(root, name);
    let store = open_store(data_dir)?;
    let mut extractor = Extractor::new(&store, repository);
    let before = extractor.files()?;

    let exclusions = store_exclusions_including_egregore(root, &[Some(data_dir)]);
    let (head, dirty) = working_tree_snapshot_excluding(root, &exclusions);
    let is_commit = matches!(head, SnapshotHead::Commit { .. });
    let edited = dirty || is_commit && working_tree_has_edits(root);
    let mut receipt = Receipt::default();
    let history = history(
        &mut extractor,
        options,
        &head,
        edited,
        before.is_empty(),
        &mut receipt,
    )?;
    // The commits are the whole of a tree without edits.
    if edited || !is_commit || !options.history {
        let report = extractor
            .scan_as(root, &head, dirty, ValidTime::now())
            .with_context(|| format!("failed to scan repository {}", root.display()))?;
        add(&mut receipt, &report.receipt);
    }
    store.save().context("failed to save the indexes")?;

    let after = extractor.files()?;
    let (mut rebuilt_files, mut reused_files) = (Vec::new(), Vec::new());
    for (path, since) in &after {
        if before.get(path) == Some(since) {
            reused_files.push(path.clone());
        } else {
            rebuilt_files.push(path.clone());
        }
    }
    let gone = before.keys().filter(|path| !after.contains_key(*path));
    let tombstoned_files: Vec<String> = gone.cloned().collect();
    let written = crate::engine::service::versions(&receipt);
    let snapshot = SourceSnapshotPayload {
        head: head.clone(),
        dirty,
        repository_id: String::new(),
        scanned_at: String::new(),
    };
    Ok(RefreshReport {
        rebuilt_count: rebuilt_files.len(),
        rebuilt_files,
        reused_count: reused_files.len(),
        reused_files,
        tombstoned_count: tombstoned_files.len(),
        tombstoned_files,
        ingest_attempted: written,
        ingest_succeeded: written,
        ingest_failed: 0,
        embed_status: "not_requested".to_owned(),
        freshness_after_refresh: freshness::classify(Some(&snapshot), &head, dirty)
            .code()
            .to_owned(),
        history,
    })
}

/// Writes the commits that the store does not have.
fn history(
    extractor: &mut Extractor<'_>,
    options: &RefreshOptions,
    head: &SnapshotHead,
    edited: bool,
    is_first: bool,
    receipt: &mut Receipt,
) -> Result<HistoryCatchUpReport> {
    if !options.history {
        return Ok(HistoryCatchUpReport::of(HISTORY_NOT_REQUESTED, None, 0, 0));
    }
    let SnapshotHead::Commit { sha } = head else {
        return Ok(HistoryCatchUpReport::of(HISTORY_NONE, None, 0, 0));
    };
    let known = extractor.has_commit(sha)?;
    // The store has the commit with the edits of the working tree, and the
    // scan that follows compares with those.
    if known && edited {
        return Ok(HistoryCatchUpReport::of(HISTORY_CURRENT, Some(sha), 0, 0));
    }
    let done = extractor
        .replay(&options.repo_path, options.newest, |_| true)
        .with_context(|| {
            let root = options.repo_path.display();
            format!("failed to read the history of {root}")
        })?;
    add(receipt, &done.receipt);
    let status = match (done.written, is_first) {
        (0, _) => HISTORY_CURRENT,
        (_, true) => HISTORY_BOOTSTRAPPED,
        (_, false) => HISTORY_ADVANCED,
    };
    let records = crate::engine::service::versions(&done.receipt);
    Ok(HistoryCatchUpReport::of(
        status,
        Some(sha),
        done.written,
        records,
    ))
}

const fn add(to: &mut Receipt, other: &Receipt) {
    to.nodes.add(other.nodes);
    to.edges.add(other.edges);
}
